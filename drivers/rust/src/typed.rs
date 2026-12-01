use std::future::Future;

use serde::de::DeserializeOwned;
use serde::{Deserialize, Serialize};
use serde_json::Value;

use crate::{Client, Error, QueryOptions, Transaction};

/// A name and its type, written as a schema declares one: `String`,
/// `Optional(Ref(people))`, `List(String)`.
#[derive(Clone, Debug, Default, PartialEq, Eq, Deserialize)]
pub struct Typed {
    pub name: String,
    #[serde(rename = "type")]
    pub of: String,
}

impl Typed {
    pub fn new(name: impl Into<String>, of: impl Into<String>) -> Self {
        Typed { name: name.into(), of: of.into() }
    }
}

/// What the server says of a statement it was asked to check: whether it
/// accepts it and, if so, what the statement takes and gives.
#[derive(Clone, Debug, Default, PartialEq, Deserialize)]
#[serde(default)]
pub struct Checked {
    /// Whether the schema accepts the statement. The rest is empty when it
    /// does not, but for `problem`.
    pub ok: bool,
    /// The collection the statement starts from.
    pub collection: String,
    /// Whether it writes.
    pub writes: bool,
    /// Whether it gives one row at most.
    pub one: bool,
    /// Every parameter with its type.
    pub takes: Vec<Typed>,
    /// The fields of each row, in order. `None` when the rows cannot be
    /// told, as for a grouping or a walk.
    pub gives: Option<Vec<Typed>>,
    /// Why the statement was not accepted, as data.
    pub problem: Option<Value>,
}

impl Checked {
    /// Why the server did not accept the statement, in its own words.
    /// Empty for one it accepted.
    pub fn reason(&self) -> &str {
        self.problem.as_ref().and_then(|problem| problem["message"].as_str()).unwrap_or("")
    }

    /// What the statement takes and gives on one line, such as
    /// `takes(id:String) gives(id:String, title:String) one`. Two
    /// statements with the same signature are used the same way by code:
    /// owlgen keeps each query's signature beside the function it wrote,
    /// and [`verify`] compares it with what the server says now. The line
    /// is the same in every language's driver.
    pub fn signature(&self) -> String {
        fn list(fields: &[Typed]) -> String {
            fields.iter().map(|field| format!("{}:{}", field.name, field.of)).collect::<Vec<_>>().join(", ")
        }
        let mut line = format!("takes({})", list(&self.takes));
        match &self.gives {
            None => line.push_str(" gives rows"),
            Some(gives) => line.push_str(&format!(" gives({})", list(gives))),
        }
        if self.one {
            line.push_str(" one");
        }
        if self.writes {
            line.push_str(" writes");
        }
        line
    }
}

/// What runs a statement: a [`Client`], or a [`Transaction`] to run it
/// inside a transaction. The functions owlgen writes take one, so each can
/// be used either way.
pub trait Querier: Sync {
    /// Run one statement within limits and decode its rows.
    fn run<T: DeserializeOwned + Send>(
        &self,
        text: &str,
        params: impl Serialize + Send,
        options: QueryOptions,
    ) -> impl Future<Output = Result<Vec<T>, Error>> + Send;
}

impl Querier for Client {
    async fn run<T: DeserializeOwned + Send>(
        &self,
        text: &str,
        params: impl Serialize + Send,
        options: QueryOptions,
    ) -> Result<Vec<T>, Error> {
        self.query_with(text, params, options).await
    }
}

impl Querier for Transaction {
    async fn run<T: DeserializeOwned + Send>(
        &self,
        text: &str,
        params: impl Serialize + Send,
        options: QueryOptions,
    ) -> Result<Vec<T>, Error> {
        self.query_with(text, params, options).await
    }
}

/// Run a statement on a client or in a transaction and decode its rows.
pub async fn many<T: DeserializeOwned + Send>(
    db: &impl Querier,
    text: &str,
    params: impl Serialize + Send,
    options: QueryOptions,
) -> Result<Vec<T>, Error> {
    db.run(text, params, options).await
}

/// Run a statement that gives one row at most and decode it. With no row
/// the error is [`Error::NoRow`].
pub async fn one<T: DeserializeOwned + Send>(
    db: &impl Querier,
    text: &str,
    params: impl Serialize + Send,
    options: QueryOptions,
) -> Result<T, Error> {
    many(db, text, params, options).await?.into_iter().next().ok_or(Error::NoRow)
}

/// Ask the server about each query again and compare the answer with the
/// signature the code was written for. `made` holds, for each query, its
/// name, its text and that signature.
///
/// The error is [`Error::QueriesChanged`], naming each query the server no
/// longer accepts, or now takes or gives something else: the schema has
/// moved on, and the code is to be made again. The `verify` owlgen writes
/// calls this with the file's own queries.
pub async fn verify(db: &Client, made: &[(&str, &str, &str)]) -> Result<(), Error> {
    let mut changed = Vec::new();
    for (name, text, signature) in made {
        let checked = db.checked(text).await?;
        if !checked.ok {
            changed.push(format!("{name}: the server does not accept it: {}", checked.reason()));
        } else if checked.signature() != *signature {
            changed.push(format!("{name}: was {signature}; is {}", checked.signature()));
        }
    }
    if changed.is_empty() {
        Ok(())
    } else {
        Err(Error::QueriesChanged(changed))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_signature_is_one_line() {
        let mut checked = Checked {
            ok: true,
            takes: vec![Typed::new("least", "Float"), Typed::new("who", "Ref(customers)")],
            gives: Some(vec![Typed::new("id", "String"), Typed::new("note", "Optional(String)")]),
            ..Checked::default()
        };
        assert_eq!(
            checked.signature(),
            "takes(least:Float, who:Ref(customers)) gives(id:String, note:Optional(String))"
        );
        checked.one = true;
        checked.writes = true;
        checked.takes.clear();
        checked.gives = Some(Vec::new());
        assert_eq!(checked.signature(), "takes() gives() one writes");
        checked.gives = None;
        checked.one = false;
        assert_eq!(checked.signature(), "takes() gives rows writes");
    }

    #[test]
    fn an_answer_is_read_whether_it_accepts_or_refuses() {
        let good: Checked = serde_json::from_str(
            r#"{"ok": true, "collection": "people", "writes": false, "one": true, "parameters": ["least"],
                "takes": [{"name": "least", "type": "Integer"}], "gives": null}"#,
        )
        .unwrap();
        assert!(good.ok && good.one && good.gives.is_none());
        assert_eq!(good.takes, [Typed::new("least", "Integer")]);
        assert_eq!(good.reason(), "");
        let bad: Checked =
            serde_json::from_str(r#"{"ok": false, "problem": {"code": "unknown_name", "message": "no field"}}"#).unwrap();
        assert!(!bad.ok);
        assert_eq!(bad.reason(), "no field");
    }
}

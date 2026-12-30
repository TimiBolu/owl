//! The part of Dgraph's gRPC interface the benchmark uses, written out from
//! `api.proto` of dgraph-io/dgo so that building needs no `protoc`.

use anyhow::Result;
use std::collections::HashMap;
use tonic::client::Grpc;
use tonic::codec::ProstCodec;
use tonic::codegen::http::uri::PathAndQuery;
use tonic::transport::Channel;

#[derive(Clone, PartialEq, prost::Message)]
pub struct Request {
    #[prost(string, tag = "4")]
    pub query: String,
    #[prost(map = "string, string", tag = "5")]
    pub vars: HashMap<String, String>,
    #[prost(bool, tag = "6")]
    pub read_only: bool,
    #[prost(bool, tag = "7")]
    pub best_effort: bool,
    #[prost(message, repeated, tag = "12")]
    pub mutations: Vec<Mutation>,
    #[prost(bool, tag = "13")]
    pub commit_now: bool,
}

#[derive(Clone, PartialEq, prost::Message)]
pub struct Mutation {
    #[prost(bytes = "vec", tag = "3")]
    pub set_nquads: Vec<u8>,
    #[prost(bytes = "vec", tag = "4")]
    pub del_nquads: Vec<u8>,
    #[prost(string, tag = "9")]
    pub cond: String,
}

#[derive(Clone, PartialEq, prost::Message)]
pub struct Response {
    #[prost(bytes = "vec", tag = "1")]
    pub json: Vec<u8>,
    #[prost(map = "string, string", tag = "12")]
    pub uids: HashMap<String, String>,
}

#[derive(Clone, PartialEq, prost::Message)]
struct Operation {
    #[prost(string, tag = "1")]
    schema: String,
}

#[derive(Clone, PartialEq, prost::Message)]
struct Payload {
    #[prost(bytes = "vec", tag = "1")]
    data: Vec<u8>,
}

pub struct Dgraph {
    runtime: tokio::runtime::Runtime,
    grpc: Grpc<Channel>,
}

impl Dgraph {
    pub fn connect(address: &'static str) -> Result<Self> {
        let runtime = tokio::runtime::Builder::new_current_thread().enable_all().build()?;
        let channel = runtime.block_on(Channel::from_static(address).tcp_nodelay(true).connect())?;
        Ok(Self { runtime, grpc: Grpc::new(channel) })
    }

    fn call<Asked, Answer>(&mut self, path: &'static str, asked: Asked) -> Result<Answer>
    where
        Asked: prost::Message + 'static,
        Answer: prost::Message + Default + 'static,
    {
        let grpc = &mut self.grpc;
        self.runtime.block_on(async {
            grpc.ready().await?;
            let codec = ProstCodec::<Asked, Answer>::default();
            Ok(grpc.unary(tonic::Request::new(asked), PathAndQuery::from_static(path), codec).await?.into_inner())
        })
    }

    pub fn alter(&mut self, schema: &str) -> Result<()> {
        let _: Payload = self.call("/api.Dgraph/Alter", Operation { schema: schema.into() })?;
        Ok(())
    }

    pub fn query(&mut self, request: Request) -> Result<Response> {
        self.call("/api.Dgraph/Query", request)
    }
}

"""A client for owl-server. Standard library only.

    from owl_client import Client

    db = Client("http://127.0.0.1:7878", token)
    rows = db.query(
        "orders.where { .customer == $who && .total >= $least }",
        {"who": "c1", "least": 100},
    )

Values belong in parameters. A parameter is never read as OQL, whatever it
contains.

A statement run on the client is its own commit and is atomic by itself.
To make several statements one step, use `Client.transaction`, which runs a
function and commits what it did, running it again if another commit got
there first.
"""

from .client import Client, Document, Params, Row, Transaction
from .errors import OwlError, OwlUnreachable
from .queries import Queries, UnknownQuery, load_queries, parse_queries
from .typed import NoRow, Querier, QueriesChanged, many, one, signature, verify_queries

__all__ = [
    "Client",
    "Document",
    "NoRow",
    "OwlError",
    "OwlUnreachable",
    "Params",
    "Querier",
    "Queries",
    "QueriesChanged",
    "Row",
    "Transaction",
    "UnknownQuery",
    "load_queries",
    "many",
    "one",
    "parse_queries",
    "signature",
    "verify_queries",
]

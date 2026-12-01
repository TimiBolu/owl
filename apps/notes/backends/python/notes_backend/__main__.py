"""Run the backend: `python -m notes_backend`."""

import sys

import uvicorn
from owl_client import OwlError, QueriesChanged

from . import notesdb
from .app import create_app
from .config import BACKEND, Settings


def main() -> None:
    settings = Settings.from_environment()
    app = create_app(settings)
    # Ask Owl whether the queries still fit its schema, and say so if they
    # do not: a field renamed in the schema is then read here, and not
    # found by whoever makes the first request that needs it. The backend
    # starts all the same, and without Owl there is no one to ask.
    try:
        notesdb.verify(app.state.database.client)
    except (QueriesChanged, OwlError) as error:
        print(f"notes ({BACKEND}): the queries were not checked against Owl's schema: {error}", file=sys.stderr, flush=True)
    print(f"notes ({BACKEND}) on http://127.0.0.1:{settings.port}, asking Owl at {settings.owl_url}", flush=True)
    uvicorn.run(app, host="127.0.0.1", port=settings.port, log_level="warning", access_log=False)


if __name__ == "__main__":
    main()

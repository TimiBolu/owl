"""Puts the app together."""

from __future__ import annotations

from collections.abc import AsyncIterator
from contextlib import asynccontextmanager

from fastapi import FastAPI

from . import errors, static
from .config import Settings
from .cors import AllowAnyOrigin
from .database import Database
from .routes import api


def create_app(settings: Settings | None = None) -> FastAPI:
    settings = settings or Settings.from_environment()

    @asynccontextmanager
    async def lifespan(app: FastAPI) -> AsyncIterator[None]:
        yield
        app.state.database.close()

    # The four backends answer the same paths and no others, so FastAPI's
    # own pages (/docs, /redoc, /openapi.json) are off, and a path with a
    # slash too many is not redirected.
    app = FastAPI(title="Notes on Owl", lifespan=lifespan, docs_url=None, redoc_url=None, openapi_url=None, redirect_slashes=False)
    app.state.settings = settings
    app.state.database = Database(settings)
    app.add_middleware(AllowAnyOrigin)
    errors.install(app)
    app.include_router(api)
    app.include_router(static.router)
    return app

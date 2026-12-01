"""What the backend reads from its environment."""

from __future__ import annotations

import os
import sys
from dataclasses import dataclass
from pathlib import Path

BACKEND = "python"
LANGUAGE = "Python " + sys.version.split()[0]


@dataclass(frozen=True)
class Settings:
    port: int
    owl_url: str
    owl_token: str
    notes_app: Path
    """The apps/notes folder: queries.oql, seed.json and web/dist are in it."""

    @property
    def queries_file(self) -> Path:
        return self.notes_app / "queries.oql"

    @property
    def seed_file(self) -> Path:
        return self.notes_app / "seed.json"

    @property
    def web_folder(self) -> Path:
        return self.notes_app / "web" / "dist"

    @classmethod
    def from_environment(cls) -> Settings:
        # This file is apps/notes/backends/python/notes_backend/config.py.
        found = Path(__file__).resolve().parents[3]
        return cls(
            port=int(os.environ.get("PORT") or "8711"),
            owl_url=os.environ.get("OWL_URL") or "http://127.0.0.1:7979",
            # A made-up value for an Owl server on your own machine.
            owl_token=os.environ.get("OWL_TOKEN") or "notes-dev-token",
            notes_app=Path(os.environ.get("NOTES_APP") or found).resolve(),
        )

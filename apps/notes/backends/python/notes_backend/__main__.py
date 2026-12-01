"""Run the backend: `python -m notes_backend`."""

import uvicorn

from .app import create_app
from .config import BACKEND, Settings


def main() -> None:
    settings = Settings.from_environment()
    app = create_app(settings)
    print(f"notes ({BACKEND}) on http://127.0.0.1:{settings.port}, asking Owl at {settings.owl_url}", flush=True)
    uvicorn.run(app, host="127.0.0.1", port=settings.port, log_level="warning", access_log=False)


if __name__ == "__main__":
    main()

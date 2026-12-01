"""The built page, served from <NOTES_APP>/web/dist.

The folder is made by the frontend's build and may not be there. Then,
as for any file that is missing, the answer is the 404 every unknown path
gets.
"""

from __future__ import annotations

from fastapi import APIRouter, Request
from fastapi.responses import FileResponse

from .errors import nothing_at

router = APIRouter()

# Python's own table calls a script application/javascript on some systems.
MEDIA_TYPES = {".js": "text/javascript", ".mjs": "text/javascript"}


# Declared last, so that it takes only what no other route did. An unknown
# GET under /api lands here too, and gets the same 404.
@router.get("/{path:path}", include_in_schema=False)
async def page_file(request: Request, path: str) -> FileResponse:
    folder = request.app.state.settings.web_folder
    if request.url.path.startswith("/api/"):
        raise nothing_at(request)
    try:
        file = (folder / (path or "index.html")).resolve()
    except (OSError, ValueError):
        raise nothing_at(request) from None
    # Resolved first, so that `..` cannot reach outside the folder.
    if folder not in file.parents or not file.is_file():
        raise nothing_at(request)
    return FileResponse(file, media_type=MEDIA_TYPES.get(file.suffix), headers={"Cache-Control": "no-store"})

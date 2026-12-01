"""Every failure leaves as `{"error": {code, message, problem?}}`.

That covers the backend's own refusals, Owl's refusals (passed on with
Owl's status and words), and what FastAPI and Starlette would otherwise
answer in their own shapes: a failed validation, an unknown path, a method
a path does not take.
"""

from __future__ import annotations

from typing import Any

from fastapi import FastAPI, Request
from fastapi.exceptions import RequestValidationError
from fastapi.responses import JSONResponse
from owl_client import OwlError, OwlUnreachable
from pydantic import ValidationError
from starlette.exceptions import HTTPException


class ApiError(Exception):
    """A refusal by the backend itself."""

    def __init__(self, status: int, code: str, message: str, problem: Any = None) -> None:
        super().__init__(message)
        self.status, self.code, self.message, self.problem = status, code, message, problem


def invalid(message: str) -> ApiError:
    return ApiError(400, "invalid_request", message)


def missing(what: str, ident: str) -> ApiError:
    return ApiError(404, "not_found", f"no {what} has the id {ident}")


def nothing_at(request: Request) -> ApiError:
    # The path as it was sent, before any %XX in it was decoded.
    raw = request.scope.get("raw_path")
    path = raw.decode("ascii", "replace") if raw else request.url.path
    if path.startswith("/api/"):
        return ApiError(404, "not_found", f"there is nothing at {request.method} {path}")
    return ApiError(404, "not_found", f"there is nothing at {path}")


def answer(status: int, code: str, message: str, problem: Any = None) -> JSONResponse:
    error = {"code": code, "message": message}
    if problem is not None:
        error["problem"] = problem
    return JSONResponse({"error": error}, status_code=status)


def _first_complaint(errors: list[Any]) -> str:
    """One validation failure in words: which field, and what is wrong with it."""
    if not errors:
        return "the request is not valid"
    first = errors[0]
    where = ".".join(str(part) for part in first.get("loc", ()) if part not in ("body", "query", "path", "header"))
    what = first.get("msg", "is not valid")
    return f"{where}: {what}" if where else what


def install(app: FastAPI) -> None:
    @app.exception_handler(ApiError)
    async def api_error(request: Request, error: ApiError) -> JSONResponse:
        return answer(error.status, error.code, error.message, error.problem)

    # OwlUnreachable is an OwlError. Starlette picks the handler of the
    # nearest class, so this one wins for it.
    @app.exception_handler(OwlUnreachable)
    async def owl_unreachable(request: Request, error: OwlUnreachable) -> JSONResponse:
        return answer(502, error.code, error.message)

    @app.exception_handler(OwlError)
    async def owl_refused(request: Request, error: OwlError) -> JSONResponse:
        return answer(error.status, error.code, error.message, error.problem)

    # FastAPI answers these with 422 and a list. Here 422 is Owl's status
    # for a refused statement, and a request the backend cannot read is 400.
    @app.exception_handler(RequestValidationError)
    async def request_not_valid(request: Request, error: RequestValidationError) -> JSONResponse:
        return answer(400, "invalid_request", _first_complaint(list(error.errors())))

    @app.exception_handler(ValidationError)
    async def body_not_valid(request: Request, error: ValidationError) -> JSONResponse:
        return answer(400, "invalid_request", _first_complaint(error.errors(include_url=False)))

    @app.exception_handler(HTTPException)
    async def http_error(request: Request, error: HTTPException) -> JSONResponse:
        # A path that exists under another method is 405 to Starlette. The
        # contract has one answer for both: nothing is there.
        if error.status_code in (404, 405):
            return await api_error(request, nothing_at(request))
        return answer(error.status_code, "http_error", str(error.detail))

    @app.exception_handler(Exception)
    async def backend_failed(request: Request, error: Exception) -> JSONResponse:
        return answer(500, "internal", f"the backend failed: {type(error).__name__}: {error}")

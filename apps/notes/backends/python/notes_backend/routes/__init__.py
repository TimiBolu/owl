"""The /api routes, grouped by what they are about."""

from fastapi import APIRouter, Depends

from ..inputs import json_object
from . import console, insights, links, notebooks, notes, search, service

# Every /api route refuses a body that is not a JSON object, whether or
# not it goes on to read one.
api = APIRouter(prefix="/api", dependencies=[Depends(json_object)])
for area in (service, notebooks, notes, links, search, insights, console):
    api.include_router(area.router)

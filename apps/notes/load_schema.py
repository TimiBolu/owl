"""Send schema.oql to the Owl server, once, on a new database.

    python3 load_schema.py

Reads OWL_URL and OWL_TOKEN as the backends do. Standard library only.
"""

import json
import os
import pathlib
import sys
import urllib.error
import urllib.request

OWL = os.environ.get("OWL_URL", "http://127.0.0.1:7979")
TOKEN = os.environ.get("OWL_TOKEN", "notes-dev-token")

source = (pathlib.Path(__file__).parent / "schema.oql").read_text()
request = urllib.request.Request(
    OWL + "/v1/script",
    data=json.dumps({"source": source}).encode(),
    headers={"Authorization": "Bearer " + TOKEN, "Content-Type": "application/json"},
)
try:
    with urllib.request.urlopen(request) as response:
        print("schema loaded:", response.read().decode())
except urllib.error.HTTPError as error:
    sys.exit("Owl refused the schema: " + error.read().decode())
except urllib.error.URLError as error:
    sys.exit("the Owl server at %s did not answer: %s" % (OWL, error.reason))

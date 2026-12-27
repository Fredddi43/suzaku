"""Submit a package update for the existing Suzaku listing from a protected tag job."""

from io import BytesIO
import json
import os
from pathlib import Path
import re
import sys
import time
from urllib.error import HTTPError
from urllib.parse import urlencode, urlsplit
from urllib.request import HTTPRedirectHandler, Request, build_opener
from uuid import UUID
from zipfile import ZipFile

from scripts.release_submit_stores import GITHUB_ONLY_RELEASES
from . import build

STORE = "https://manage.devcenter.microsoft.com"
APP = STORE + "/v1.0/my/applications/9NDL6WX7CZ6B"
ACCEPTED = {"PreProcessing", "Certification", "PendingPublication", "Publishing", "Published", "Release"}


class NoRedirect(HTTPRedirectHandler):
    def redirect_request(self, *args):
        return None


def request(method, url, data=None, headers=None):
    # Never print a request URL, response body or exception containing temporary credentials.
    req = Request(url, data=data, headers=headers or {}, method=method)
    try:
        with build_opener(NoRedirect).open(req, timeout=180) as response:
            return json.loads(response.read() or b"{}")
    except HTTPError as error:
        raise RuntimeError(f"{method} to {urlsplit(url).hostname} failed (HTTP {error.code})") from None
    except (OSError, ValueError):
        raise RuntimeError(f"{method} to {urlsplit(url).hostname} failed") from None


def login():
    tenant, client = (UUID(os.environ[key]) for key in ("STORE_TENANT_ID", "STORE_CLIENT_ID"))
    url = os.environ["ACTIONS_ID_TOKEN_REQUEST_URL"]
    audience = urlencode({"audience": "api://AzureADTokenExchange"})
    assertion = request("GET", url + ("&" if "?" in url else "?") + audience,
                        headers={"Authorization": "Bearer " + os.environ["ACTIONS_ID_TOKEN_REQUEST_TOKEN"]})
    body = urlencode({
        "client_id": str(client),
        "grant_type": "client_credentials",
        "client_assertion_type": "urn:ietf:params:oauth:client-assertion-type:jwt-bearer",
        "client_assertion": assertion["value"],
        "resource": STORE,
    }).encode()
    response = request("POST", f"https://login.microsoftonline.com/{tenant}/oauth2/token",
                       body, {"Content-Type": "application/x-www-form-urlencoded"})
    return response["access_token"]


def validate(path, version):
    with ZipFile(path) as package:
        if package.read("AppxManifest.xml") != build.manifest(version):
            raise ValueError("Wrong Store identity, architecture or release version")
        if package.testzip() or not set(build.PROGRAMS).issubset(package.namelist()):
            raise ValueError("Invalid MSIX payload")


def submission_url(record):
    sid = str(record["id"])
    if not re.fullmatch("[0-9]+", sid):
        raise ValueError("Unexpected Partner Center submission ID")
    return APP + "/submissions/" + sid


def x64(submission):
    matches = [p for p in submission["applicationPackages"]
               if p.get("architecture", "").lower() == "x64" and p.get("fileStatus") == "Uploaded"]
    if len(matches) != 1:
        raise ValueError("Expected exactly one published x64 package")
    return matches[0]


def submit(path, version, token):
    def api(method, url, document=None):
        return request(method, url, None if document is None else json.dumps(document).encode(),
                       {"Authorization": "Bearer " + token, "Content-Type": "application/json"})

    app = api("GET", APP)
    if app["packageIdentityName"] != build.NAME:
        raise ValueError("Wrong Partner Center product")
    published = app.get("lastPublishedApplicationSubmission")
    pending = app.get("pendingApplicationSubmission")
    expected = build.package_version(version)
    if pending:
        existing = api("GET", submission_url(pending))
        if existing["status"] in ACCEPTED and x64(existing)["version"] == expected:
            return "Already submitted"
        raise RuntimeError("Another draft or review is pending. Check Partner Center before retrying.")
    if not published:
        raise RuntimeError("The first Partner Center submission must be published before API updates")
    current = x64(api("GET", submission_url(published)))["version"]
    if current == expected:
        return "Already published"
    if tuple(map(int, current.split("."))) > tuple(map(int, expected.split("."))):
        raise ValueError("Refusing to downgrade the Store package")

    # POST copies the live listing, including its pricing, availability, images and ratings.
    draft = api("POST", APP + "/submissions")
    url = submission_url(draft)
    if draft["status"] != "PendingCommit" or x64(draft)["version"] != current:
        raise ValueError("Unexpected draft state. Inspect Partner Center before retrying.")
    upload = draft["fileUploadUrl"]
    dest = urlsplit(upload)
    if dest.scheme != "https" or not (dest.hostname or "").endswith(".blob.core.windows.net"):
        raise ValueError("Unexpected package upload destination")
    x64(draft)["fileStatus"] = "PendingDelete"
    draft["applicationPackages"].append({
        "fileName": path.name, "fileStatus": "PendingUpload",
        "minimumDirectXVersion": "None", "minimumSystemRam": "None",
    })
    api("PUT", url, draft)
    payload = BytesIO()
    with ZipFile(payload, "w") as archive:
        archive.write(path, path.name)
    request("PUT", upload, payload.getvalue(), {"x-ms-blob-type": "BlockBlob", "Content-Type": "application/zip"})
    api("POST", url + "/commit")
    for _ in range(60):
        status = api("GET", url + "/status")["status"]
        if status in ACCEPTED:
            return status
        if status not in {"CommitStarted", "PendingCommit"}:
            raise RuntimeError("Microsoft did not accept the submission. Inspect the Partner Center report.")
        time.sleep(10)
    raise RuntimeError("Microsoft has not confirmed the commit. Check Partner Center before retrying.")


def main(version):
    if os.environ.get("GITHUB_EVENT_NAME") != "push" or os.environ.get("GITHUB_REF") != f"refs/tags/v{version}":
        raise ValueError("Store submission requires a matching release tag push")
    if version in GITHUB_ONLY_RELEASES:
        print("GitHub-only release")
        return
    path = Path("target/store") / f"Suzaku-{version}-x64.msix"
    validate(path, version)
    if not any(os.environ.get(key) for key in ("STORE_TENANT_ID", "STORE_CLIENT_ID")):
        print("::warning::Store submission inactive. Configure Entra federation in microsoft-store.")
        return
    print("Partner Center:", submit(path, version, login()))


if __name__ == "__main__":
    try:
        main(sys.argv[1])
    except RuntimeError as error:
        sys.exit(str(error))
    except Exception as error:
        sys.exit(f"Partner Center submission failed ({type(error).__name__}). Check configuration and draft status.")

"""Exchange flat SDH bundles within one Gitea run, without host-cached Actions."""

import base64
import hashlib
import json
import os
import re
import shutil
import sys
import tempfile
import zipfile
from pathlib import Path
from urllib.parse import urlencode, urlsplit
from urllib.request import HTTPRedirectHandler, Request, build_opener


class NoRedirect(HTTPRedirectHandler):
    def redirect_request(self, *args):
        return None


def request(url, method, data=None, headers=None):
    req = Request(url, data=data, headers=headers or {}, method=method)
    return build_opener(NoRedirect).open(req, timeout=120)


class Artifacts:
    def __init__(self, server, token):
        url = urlsplit(server)
        if url.scheme != "https" or not url.hostname or url.username is not None or url.query or url.fragment:
            raise ValueError("Expected the runner's HTTPS server")
        self.service = server.rstrip("/") + "/twirp/github.actions.results.api.v1.ArtifactService/"
        self.token = token
        # Only routing IDs come from the runner token; Gitea authenticates each RPC.
        claims = json.loads(base64.urlsafe_b64decode(token.split(".")[1] + "==="))
        scope, = [v for v in claims["scp"].split() if v.startswith("Actions.Results:")]
        _, self.run, self.job = scope.split(":")

    def rpc(self, method, name, **params):
        params.update(name=name, workflowRunBackendId=self.run, workflowJobRunBackendId=self.job)
        headers = {"Authorization": "Bearer " + self.token, "Content-Type": "application/json"}
        with request(self.service + method, "POST", json.dumps(params).encode(), headers) as response:
            result = json.load(response)
        if result.get("ok") is False:
            raise ValueError(method)
        return result

    def upload(self, name, directory):
        with tempfile.TemporaryFile() as stream:
            with zipfile.ZipFile(stream, "w") as archive:
                for path in sorted(directory.iterdir()):
                    if path.is_symlink() or not path.is_file():
                        raise ValueError("Expected regular bundle files")
                    archive.write(path, path.name)
                if not archive.namelist():
                    raise ValueError("Empty artifact")
            size = stream.tell()
            stream.seek(0)
            url = self.rpc("CreateArtifact", name, version=4)["signedUploadUrl"]
            if not url.startswith(self.service + "UploadArtifact?"):
                raise ValueError("Unexpected upload destination")
            ids = []
            digest = hashlib.sha256()
            while chunk := stream.read(4 * 1024 * 1024):
                digest.update(chunk)
                block = base64.b64encode(f"{len(ids):06}".encode()).decode()
                ids.append(f"<Latest>{block}</Latest>")
                target = url + "&" + urlencode({"comp": "block", "blockid": block})
                with request(target, "PUT", chunk, {"Content-Type": "application/octet-stream"}):
                    pass
            body = f"<BlockList>{''.join(ids)}</BlockList>".encode()
            with request(url + "&comp=blocklist", "PUT", body, {"Content-Type": "application/xml"}):
                pass
            result = self.rpc("FinalizeArtifact", name, size=str(size), hash="sha256:" + digest.hexdigest())
            if not result.get("artifactId"):
                raise ValueError("Unconfirmed upload")
            print(f"Uploaded {name}: {size} bytes")

    def download(self, name, directory):
        url = self.rpc("GetSignedArtifactURL", name)["signedUrl"]
        if not url.startswith(self.service + "DownloadArtifact?"):
            raise ValueError("Unexpected download destination")
        with tempfile.TemporaryFile() as stream:
            with request(url, "GET") as response:
                shutil.copyfileobj(response, stream)
            with zipfile.ZipFile(stream) as archive:
                directory.mkdir(parents=True)
                for item in archive.infolist():
                    if not re.fullmatch(r"build\.json|Solo\.Dev\.Hub_[A-Za-z0-9_.-]+", item.filename):
                        raise ValueError("Expected flat SDH artifact")
                    with archive.open(item) as src, (directory / item.filename).open("xb") as dst:
                        shutil.copyfileobj(src, dst)


if __name__ == "__main__":
    try:
        client = Artifacts(os.environ["GITHUB_SERVER_URL"], os.environ["ACTIONS_RUNTIME_TOKEN"])
        root = Path("dist-ci")
        if sys.argv[1:] == ["download"]:
            for platform in ("windows", "linux", "macos"):
                client.download(platform, root / platform)
        elif sys.argv[1:] in (["upload", "linux"], ["upload", "verified-release"]):
            name = sys.argv[2]
            client.upload(name, root / ("verified" if name == "verified-release" else name))
        else:
            raise ValueError("Unexpected action")
    except Exception as exc:
        # Exceptions can contain a signed blob URL.
        sys.exit(f"Artifact transfer failed: {type(exc).__name__}, HTTP {getattr(exc, 'code', '-')}")

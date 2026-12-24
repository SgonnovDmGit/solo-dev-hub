import base64
import hashlib
import io
import json
import tempfile
import unittest
import xml.etree.ElementTree as ET
import zipfile
from pathlib import Path
from unittest.mock import patch
from urllib.parse import parse_qs, urlsplit

from gitea_artifacts import Artifacts


class ArtifactTest(unittest.TestCase):
    def setUp(self):
        claims = base64.urlsafe_b64encode(b'{"scp":"Actions.Results:71:31"}').decode()
        self.client = Artifacts("https://ci.example.org/git", "test." + claims + ".test")
        tmp = tempfile.TemporaryDirectory()
        self.addCleanup(tmp.cleanup)
        self.root = Path(tmp.name)

    def test_multiblock_round_trip(self):
        blocks = {}
        blobs = {}
        service = self.client.service

        def exchange(url, method, data=None, headers=None):
            self.assertTrue(url.startswith(service))
            if method == "POST":
                self.assertEqual(headers["Authorization"], "Bearer " + self.client.token)
                body = json.loads(data)
                self.assertEqual(body["workflowRunBackendId"], "71")
                if url.endswith("CreateArtifact"):
                    result = {"ok": True, "signedUploadUrl": service + "UploadArtifact?sig=x"}
                elif url.endswith("FinalizeArtifact"):
                    self.assertEqual(int(body["size"]), len(blobs["zip"]))
                    self.assertEqual(body["hash"], "sha256:" + hashlib.sha256(blobs["zip"]).hexdigest())
                    result = {"ok": True, "artifactId": "1"}
                else:
                    result = {"signedUrl": service + "DownloadArtifact?sig=x"}
                return io.BytesIO(json.dumps(result).encode())
            self.assertNotIn("Authorization", headers or {})
            if method == "GET":
                return io.BytesIO(blobs["zip"])
            query = parse_qs(urlsplit(url).query)
            if query["comp"] == ["block"]:
                blocks[query["blockid"][0]] = data
            else:
                blobs["zip"] = b"".join(blocks[e.text] for e in ET.fromstring(data))
            return io.BytesIO()

        package = self.root / "Solo.Dev.Hub_1.2.3_amd64.deb"
        package.write_bytes(b"x" * (5 * 1024 * 1024))
        with patch("gitea_artifacts.request", exchange):
            self.client.upload("linux", self.root)
            self.client.download("linux", self.root / "out")
        self.assertGreater(len(blocks), 1)
        self.assertEqual(package.read_bytes(), (self.root / "out" / package.name).read_bytes())

    def test_reject_other_server_and_nested_archive(self):
        with patch.object(self.client, "rpc", return_value={"signedUrl": "https://other.example.org/x"}), \
                patch("gitea_artifacts.request") as send:
            with self.assertRaises(ValueError):
                self.client.download("windows", self.root / "out")
            send.assert_not_called()
        blob = io.BytesIO()
        with zipfile.ZipFile(blob, "w") as archive:
            archive.writestr("../build.json", "unexpected")
        blob.seek(0)
        url = self.client.service + "DownloadArtifact?sig=x"
        with patch.object(self.client, "rpc", return_value={"signedUrl": url}), \
                patch("gitea_artifacts.request", return_value=blob):
            with self.assertRaises(ValueError):
                self.client.download("windows", self.root / "out")
        self.assertFalse((self.root / "build.json").exists())


if __name__ == "__main__":
    unittest.main()

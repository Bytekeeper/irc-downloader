"""Offers the add-on to Kodi's "Install from zip file" on port 8000."""
import io
import re
import zipfile
from http.server import BaseHTTPRequestHandler, ThreadingHTTPServer
from pathlib import Path

PORT = 8000
ADDON = Path(__file__).parent / "plugin.video.irc_downloader"
ZIP_NAME = ADDON.name + ".zip"


def zipped_addon():
    buffer = io.BytesIO()
    with zipfile.ZipFile(buffer, "w", zipfile.ZIP_DEFLATED) as archive:
        for path in sorted(ADDON.rglob("*")):
            if path.is_file() and "__pycache__" not in path.parts:
                archive.write(path, path.relative_to(ADDON.parent))
    return buffer.getvalue()


class Handler(BaseHTTPRequestHandler):
    pages = {
        "/": ("text/html", f'<html><body><a href="{ZIP_NAME}">{ZIP_NAME}</a>\n</body></html>'.encode()),
        "/" + ZIP_NAME: ("application/zip", zipped_addon()),
    }

    def do_GET(self):
        if self.path not in self.pages:
            self.send_error(404)
            return
        content_type, content = self.pages[self.path]
        start, end = 0, len(content)
        # Kodi reads zip files in parts and crashes if the server ignores that.
        part = re.fullmatch(r"bytes=(\d+)-(\d*)", self.headers.get("Range", ""))
        if part:
            start = int(part[1])
            end = min(end, int(part[2]) + 1) if part[2] else end
            if start >= end:
                self.send_error(416)
                return
        self.send_response(206 if part else 200)
        if part:
            self.send_header("Content-Range", f"bytes {start}-{end - 1}/{len(content)}")
        self.send_header("Accept-Ranges", "bytes")
        self.send_header("Content-Type", content_type)
        self.send_header("Content-Length", str(end - start))
        self.end_headers()
        if self.command == "GET":
            self.wfile.write(content[start:end])

    do_HEAD = do_GET


print(f"Add http://<address of this PC>:{PORT} as a source in Kodi. Stop with Ctrl+C.")
ThreadingHTTPServer(("", PORT), Handler).serve_forever()

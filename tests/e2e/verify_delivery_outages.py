"""Exercise the built CLI against deterministic localhost playlists."""
import argparse
import concurrent.futures
import http.server
import json
import subprocess
import threading
import time

from mock_all import sei_caption_hdr_ts


def main(binary: str) -> None:
    started = time.monotonic()
    segment = sei_caption_hdr_ts()

    class Media(http.server.BaseHTTPRequestHandler):
        def log_message(self, *_):
            pass

        def do_GET(self):
            url = self.path.split("?")[0]
            status = 200
            if url == "/auth.m3u8":
                status, body = 401, b""
            elif url.endswith(".m3u8"):
                elapsed = int(time.monotonic() - started)
                epoch = 0 if ("frozen" in url or "vod" in url or ("resume" in url and elapsed < 5)) else elapsed
                name = "missing" if "missing" in url else "media"
                body = (
                    f"#EXTM3U\n#EXT-X-VERSION:3\n#EXT-X-TARGETDURATION:1\n#EXT-X-MEDIA-SEQUENCE:{epoch}\n"
                    + "".join(f"#EXTINF:1,\n/{name}{i}.ts\n" for i in range(epoch, epoch + 3))
                    + ("#EXT-X-ENDLIST\n" if "vod" in url else "")
                ).encode()
            elif url.startswith("/media"):
                body = segment
            else:
                status, body = 404, b""
            self.send_response(status)
            self.send_header("Content-Length", str(len(body)))
            self.end_headers()
            try:
                self.wfile.write(body)
            except (BrokenPipeError, ConnectionResetError):
                pass

    with http.server.ThreadingHTTPServer(("127.0.0.1", 0), Media) as server:
        worker = threading.Thread(target=server.serve_forever, daemon=True)
        worker.start()
        root = f"http://127.0.0.1:{server.server_port}"

        def run(path: str):
            result = subprocess.run(
                [binary, root + path, "--summary", "-f", "json", "-t", "9", "--interval", "350"],
                capture_output=True, text=True, timeout=19, check=False,
            )
            return result.returncode, json.loads(result.stdout)

        try:
            with concurrent.futures.ThreadPoolExecutor() as pool:
                auth, missing, frozen, resume, fresh, vod = pool.map(
                    run, ["/auth.m3u8?token=dummy-private-value", "/missing.m3u8",
                          "/frozen.m3u8", "/resume.m3u8", "/fresh.m3u8", "/vod.m3u8"]
                )
        finally:
            server.shutdown()
            worker.join()

    code, report = auth
    assert code == 1 and report["last_http_status"] == 401, auth
    assert "401" in report["last_error"], auth
    assert "dummy-private-value" not in json.dumps(report), auth
    print("401: redacted JSON error")

    code, report = missing
    assert code == 1 and report["last_http_status"] == 404, missing
    assert not report["saw_segment"] and "404" in report["last_error"], missing
    print("404: media request status and reason")

    code, report = frozen
    assert code == 1 and report["status"] == "DEGRADED", frozen
    assert report["origin_stalls"] == len(report["outages"]) == 1, frozen
    assert report["outages"][0]["recovered_unix_ms"] is None, frozen
    print("Frozen: one active outage, not LIVE")

    code, report = resume
    assert code == 1 and report["origin_stalls"] == len(report["outages"]) == 1, resume
    event = report["outages"][0]
    assert event["recovered_unix_ms"] is not None and event["duration_ms"] > 0, resume
    assert report["status"] == "LIVE", resume
    print("Recovery: the same outage closes on delivered media")

    code, report = fresh
    assert code == 0 and report["health_scope"] == "delivery", fresh
    assert report["origin_stalls"] == 0 and not report.get("outages"), fresh
    print("Healthy: delivery pass, no false outage")

    code, report = vod
    assert code == 0 and report["status"] == "VOD", vod
    assert "rebuffer_probability_pct" not in report and "virtual_buffer_secs" not in report, vod
    print("Finite VOD: no live buffer risk score")


if __name__ == "__main__":
    parser = argparse.ArgumentParser()
    parser.add_argument("binary")
    main(parser.parse_args().binary)

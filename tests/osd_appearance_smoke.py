#!/usr/bin/env python3
"""Opt-in native OSD appearance/persistence checks; no Mixxx or audio devices."""
import base64
import json
import os
from pathlib import Path
import re
import secrets
import shutil
import signal
import socket
import subprocess
import tempfile
import threading
import time

ROOT = Path(__file__).resolve().parent.parent


def read_ppm(path):
    magic, dimensions, maximum, pixels = path.read_bytes().split(b"\n", 3)
    assert magic == b"P6" and maximum == b"255"
    width, height = map(int, dimensions.split())
    assert len(pixels) == width * height * 3
    return width, height, pixels


def main():
    subprocess.run(["cargo", "build", "--locked", "--manifest-path", str(ROOT / "Cargo.toml")], check=True)
    captures = ROOT / "target/gui-smoke/appearance" / ("run-" + secrets.token_hex(4))
    captures.mkdir(parents=True, exist_ok=True)
    with tempfile.TemporaryDirectory(prefix="mixxx-osd-appearance-") as temporary:
        directory = Path(temporary)
        clip = directory / "blue.mp4"
        subprocess.run([
            "ffmpeg", "-n", "-hide_banner", "-loglevel", "error",
            "-f", "lavfi", "-i", "color=c=blue:size=640x360:rate=30",
            "-t", "2", "-an", "-c:v", "libx264", "-pix_fmt", "yuv420p", str(clip),
        ], check=True)
        system_font = subprocess.check_output(["fc-match", "-f", "%{file}", "DejaVu Sans"], text=True).strip()
        font = directory / "Custom.TTF"
        shutil.copyfile(system_font, font)
        defaults = dict(font="sans", font_path="", font_size=28, font_color=[255, 255, 255],
                        background_color=[0, 0, 0], background_opacity=75)
        cases = {
            "default": defaults,
            "large-monospace": dict(defaults, font="monospace", font_size=56,
                                    font_color=[0, 255, 0], background_color=[255, 0, 0],
                                    background_opacity=100),
            "transparent": dict(defaults, font_size=40, font_color=[255, 255, 0],
                                 background_color=[255, 0, 0], background_opacity=0),
            "half-opacity": dict(defaults, background_color=[255, 0, 0], background_opacity=50),
            "custom-font": dict(defaults, font="custom", font_path=str(font), font_size=48),
            "missing-font": dict(defaults, font="custom", font_path=str(directory / "missing.ttf")),
        }
        os.environ["MIXXX_OSD_PASSWORD"] = secrets.token_hex(24)
        glyph_counts = {}
        for name, appearance in cases.items():
            configuration = directory / name
            settings_dir = configuration / "mixxx-osd"
            settings_dir.mkdir(parents=True, mode=0o700)
            settings_file = settings_dir / "settings.json"
            settings_file.write_text(json.dumps(dict(
                version=1, club_night="Appearance verification", video_path="", osd=appearance)))
            # Reopen one saved configuration to test restoration as well as saving.
            for launch in range(2 if name == "large-monospace" else 1):
                capture_dir = captures / f"{name}-{launch}"
                capture_dir.mkdir(exist_ok=True)
                environment = os.environ.copy()
                environment.update(
                    XDG_CONFIG_HOME=str(configuration), MIXXX_OSD_PORT="0",
                    MIXXX_OSD_TEST_FRAME_PROBE="1", MIXXX_OSD_TEST_CAPTURE_DIR=str(capture_dir))
                app = subprocess.Popen([
                    str(ROOT / "target/debug/mixxx-osd"), "--gui", "--icecast", "--windowed", "--video", str(clip),
                ], env=environment, stdout=subprocess.DEVNULL, stderr=subprocess.PIPE, text=True)
                logs = []
                reader = threading.Thread(target=lambda: logs.extend(app.stderr), daemon=True)
                reader.start()
                source = None

                def wait(predicate, label):
                    deadline = time.monotonic() + 10
                    while not predicate():
                        assert app.poll() is None, f"Application exited: {name}: {label}"
                        assert time.monotonic() < deadline, f"Timed out: {name}: {label}"
                        time.sleep(0.05)

                try:
                    wait(lambda: any("Video frame rendered" in line for line in logs), "video")
                    if name == "custom-font":
                        wait(lambda: any("OSD custom font loaded." in line for line in logs), "custom font")
                    if name == "missing-font":
                        wait(lambda: any("OSD font fallback:" in line for line in logs), "safe font fallback")
                    port = int(re.search(r"Listening on 127\.0\.0\.1:(\d+)", "".join(logs))[1])
                    authorization = base64.b64encode(("source:" + os.environ["MIXXX_OSD_PASSWORD"]).encode()).decode()
                    source = socket.create_connection(("127.0.0.1", port), timeout=3)
                    source.sendall((
                        f"SOURCE /mixxx-osd HTTP/1.0\r\nAuthorization: Basic {authorization}\r\n\r\n"
                    ).encode())
                    assert b"200 OK" in source.recv(4096)
                    with socket.create_connection(("127.0.0.1", port), timeout=3) as metadata:
                        metadata.sendall((
                            "GET /admin/metadata?mount=/mixxx-osd&mode=updinfo"
                            "&artist=Test+Artist&title=Readable+Projector+Title HTTP/1.0\r\n"
                            f"Authorization: Basic {authorization}\r\n\r\n"
                        ).encode())
                        assert b"200 OK" in metadata.recv(4096)
                    capture = capture_dir / "actual-osd-01.ppm"
                    wait(capture.exists, "painted appearance")
                    time.sleep(0.1)
                    width, height, pixels = read_ppm(capture)
                    lower = pixels[(height // 3) * width * 3:]
                    triples = list(zip(lower[::3], lower[1::3], lower[2::3]))
                    expected = appearance["font_color"]
                    def same_color(pixel):
                        return all(abs(actual - desired) < 20 for actual, desired in zip(pixel, expected))
                    glyphs = sum(same_color(pixel) for pixel in triples)
                    assert glyphs > 200, f"Configured text color missing: {name}"
                    glyph_counts[name] = glyphs
                    red = sum(r > 230 and g < 25 and b < 25 for r, g, b in triples)
                    if name == "large-monospace":
                        assert red > 5000, "Opaque red panel missing"
                    if name == "transparent":
                        assert red == 0, "Transparent panel left colored pixels"
                    if name == "half-opacity":
                        assert sum(50 < r < 230 and g < 25 and 50 < b < 230
                                   for r, g, b in triples) > 2000, "Half-opacity compositing missing"
                    assert tuple(pixels[:3]) == (0, 0, 255), "Appearance controls changed the video background"
                    # More than one full clip proves font loading did not stop playback.
                    if name == "custom-font":
                        time.sleep(2.2)
                    app.send_signal(signal.SIGINT)
                    assert app.wait(timeout=10) == 0
                    reader.join(timeout=2)
                    restored = json.loads(settings_file.read_text())
                    assert restored["osd"] == appearance, (name, restored["osd"])
                    assert restored["video_path"] == str(clip)
                    assert restored["club_night"] == "Appearance verification"
                    print(f"PASS: {name}, launch {launch + 1}: rendered appearance and saved settings")
                finally:
                    if source:
                        source.close()
                    if app.poll() is None:
                        app.kill()
                        app.wait(timeout=5)
                    reader.join(timeout=2)
                    credential = os.environ["MIXXX_OSD_PASSWORD"]
                    encoded = base64.b64encode(("source:" + credential).encode()).decode()
                    diagnostic = "".join(logs).replace(credential, "[redacted]").replace(encoded, "[redacted]")
                    (capture_dir / "application.log").write_text(diagnostic)
        assert glyph_counts["large-monospace"] > glyph_counts["default"] * 2, "Larger size did not enlarge text"
        print("PASS: larger font produces substantially more visible text pixels.")


if __name__ == "__main__":
    main()

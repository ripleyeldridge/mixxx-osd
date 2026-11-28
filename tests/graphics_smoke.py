#!/usr/bin/env python3
"""Opt-in native graphics smoke test; deliberately not run by cargo test."""
import argparse
import base64
import json
import os
from pathlib import Path
import re
import secrets
import signal
import socket
import subprocess
import tempfile
import threading
import time


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--x11", action="store_true")
    parser.add_argument("--capture", action="store_true", help="also capture X11 windows with ImageMagick")
    parser.add_argument("--interactive", action="store_true",
                        help="also inject X11 input (requires --x11 and a compositor allowing activation)")
    args = parser.parse_args()
    if (args.interactive or args.capture) and not args.x11:
        parser.error("--interactive and --capture require --x11")
    root = Path(__file__).resolve().parent.parent
    subprocess.run(["cargo", "build", "--locked", "--manifest-path", str(root / "Cargo.toml")], check=True)
    captures = root / "target/gui-smoke"
    captures.mkdir(parents=True, exist_ok=True)

    with tempfile.TemporaryDirectory(prefix="mixxx-osd-video-") as directory:
        clip = Path(directory) / "pattern.mp4"
        subprocess.run([
            "ffmpeg", "-n", "-hide_banner", "-loglevel", "error",
            "-f", "lavfi", "-i", "testsrc2=size=640x360:rate=30",
            "-t", "2", "-an", "-c:v", "libx264", "-pix_fmt", "yuv420p", str(clip),
        ], check=True)
        os.environ["MIXXX_OSD_PASSWORD"] = secrets.token_hex(24)
        environment = os.environ.copy()
        environment["MIXXX_OSD_PORT"] = "0"
        environment["XDG_CONFIG_HOME"] = str(Path(directory) / "config")
        if args.x11:
            environment.pop("WAYLAND_DISPLAY", None)
            environment.pop("WAYLAND_SOCKET", None)
        app = subprocess.Popen([
            str(root / "target/debug/mixxx-osd"), "--gui", "--windowed", "--video", str(clip),
        ], env=environment, stdout=subprocess.DEVNULL, stderr=subprocess.PIPE, text=True)
        logs = []
        reader = threading.Thread(target=lambda: logs.extend(app.stderr), daemon=True)
        reader.start()
        source = None

        def wait_for(predicate, message):
            deadline = time.monotonic() + 10
            while not predicate():
                if app.poll() is not None:
                    raise AssertionError("Application exited before " + message)
                if time.monotonic() > deadline:
                    raise AssertionError("Timed out: " + message)
                time.sleep(0.1)

        def xdo(*arguments):
            return subprocess.check_output(["xdotool", *map(str, arguments)], text=True, timeout=5).strip()

        def find_window(suffix):
            windows = xdo("search", "--all", "--pid", app.pid, "--name", "mixxx-osd.*" + suffix).splitlines()
            assert len(windows) == 1
            return windows[0]

        def capture(window, name):
            subprocess.run(["import", "-window", window, str(captures / name)], check=True, timeout=5)

        def click(window, x, y):
            xdo("windowactivate", "--sync", window)
            xdo("mousemove", "--window", window, x, y)
            xdo("click", "1")
            time.sleep(0.4)

        try:
            wait_for(lambda: any("Video frame rendered" in line for line in logs), "video frame")
            match = re.search(r"Listening on 127\.0\.0\.1:(\d+)", "".join(logs))
            assert match
            port = int(match.group(1))
            auth = base64.b64encode(
                ("source:" + os.environ["MIXXX_OSD_PASSWORD"]).encode()
            ).decode()
            source = socket.create_connection(("127.0.0.1", port), timeout=3)
            source.sendall((
                "SOURCE /mixxx-osd HTTP/1.0\r\nAuthorization: Basic " + auth + "\r\n\r\n"
            ).encode())
            assert b"200 OK" in source.recv(4096)
            with socket.create_connection(("127.0.0.1", port), timeout=3) as update:
                update.sendall((
                    "GET /admin/metadata?mount=/mixxx-osd&mode=updinfo"
                    "&artist=mixxx-osd&title=Projection+test HTTP/1.0\r\n"
                    "Authorization: Basic " + auth + "\r\n\r\n"
                ).encode())
                assert b"200 OK" in update.recv(4096)
            time.sleep(5)  # More than two clip lengths, exercising the loop.
            assert app.poll() is None

            if args.x11:
                output, controls = find_window("Output"), find_window("Controls")
                if args.capture:
                    capture(output, "output-x11.png")
                    capture(controls, "controls-x11.png")
                xdo("windowsize", output, 800, 450)
                time.sleep(0.4)

            if args.interactive:
                click(controls, 117, 186)  # Pause.
                wait_for(lambda: any("Video paused." in line for line in logs), "pause confirmed by mpv")
                if args.capture:
                    capture(controls, "paused-controls.png")
                    capture(output, "paused-a.png")
                    time.sleep(0.6)
                    capture(output, "paused-b.png")
                    subprocess.run([
                        "compare", "-metric", "AE", str(captures / "paused-a.png"),
                        str(captures / "paused-b.png"), "null:",
                    ], check=True, stdout=subprocess.DEVNULL, stderr=subprocess.DEVNULL, timeout=5)
                click(controls, 117, 186)  # Resume.
                wait_for(lambda: any("Video resumed." in line for line in logs), "resume confirmed by mpv")
                click(controls, 181, 276)  # Blackout.
                wait_for(lambda: any("Blackout on." in line for line in logs), "blackout enabled")
                if args.capture:
                    capture(output, "blackout.png")
                click(controls, 181, 276)
                wait_for(lambda: any("Blackout off." in line for line in logs), "blackout disabled")
                xdo("windowactivate", "--sync", output)
                xdo("key", "Escape")
                wait_for(lambda: any("Audience output stopped" in line for line in logs), "Escape closes output")
                assert app.poll() is None
                click(controls, 48, 276)  # Recreate output.
                wait_for(lambda: sum("Video frame rendered" in line for line in logs) >= 2, "output restarts")

            app.send_signal(signal.SIGINT)
            assert app.wait(timeout=10) == 0, "Unclean application shutdown"
            reader.join(timeout=2)
            assert os.environ["MIXXX_OSD_PASSWORD"] not in "".join(logs), "Credential disclosure"
            settings = json.loads(
                (Path(directory) / "config/mixxx-osd/settings.json").read_text()
            )
            assert settings["video_path"] == str(clip), "Last video path was not saved"
            assert settings["club_night"] == "Club night", "Club-night preference was not saved"
            print("PASS: native video/metadata smoke test, loop and clean shutdown.")
            if args.x11:
                print("X11 playback and a resize request tested.")
                if args.capture or args.interactive:
                    print("Review application-only screenshots in", captures)
            if args.interactive:
                print("Pause/resume, blackout and output restart tested with injected X11 input.")
        except Exception:
            print("Application diagnostics:\n" + "".join(logs).replace(
                os.environ["MIXXX_OSD_PASSWORD"], "[redacted]"
            ))
            raise
        finally:
            if source:
                source.close()
            if app.poll() is None:
                app.kill()
                app.wait()


if __name__ == "__main__":
    main()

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
import struct
import subprocess
import tempfile
import threading
import time


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--x11", action="store_true")
    parser.add_argument("--sync-midi", action="store_true", help="also start the optional MIDI timing input")
    parser.add_argument("--follow", action="store_true", help="test real windowed following with synthetic ALSA reports (requires aplaymidi)")
    parser.add_argument("--follow-auto", action="store_true", help="also verify automatic deck 1 -> deck 2 handover")
    parser.add_argument("--deck-mix", action="store_true", help="test automatically detected videos and advert recovery using independent players")
    parser.add_argument("--missing-advert", action="store_true", help="with --deck-mix, verify missing advert does not stop deck rendering")
    parser.add_argument("--capture", action="store_true", help="also capture X11 windows with ImageMagick")
    parser.add_argument("--interactive", action="store_true",
                        help="also inject X11 input (requires --x11 and a compositor allowing activation)")
    args = parser.parse_args()
    if args.missing_advert and not args.deck_mix:
        parser.error("--missing-advert requires --deck-mix")
    if args.deck_mix and (args.follow or args.follow_auto or args.interactive):
        parser.error("--deck-mix cannot be combined with follow or interactive input tests")
    args.follow = args.follow or args.follow_auto
    if (args.interactive or args.capture) and not args.x11:
        parser.error("--interactive and --capture require --x11")
    if args.follow and args.interactive:
        parser.error("manual-control input tests cannot run while following owns pause")
    root = Path(__file__).resolve().parent.parent
    subprocess.run(["cargo", "build", "--locked", "--manifest-path", str(root / "Cargo.toml")], check=True)
    captures = root / "target/gui-smoke"
    captures.mkdir(parents=True, exist_ok=True)

    with tempfile.TemporaryDirectory(prefix="mixxx-osd-video-") as directory:
        clip = Path(directory) / "pattern.mp4"
        subprocess.run([
            "ffmpeg", "-n", "-hide_banner", "-loglevel", "error",
            "-f", "lavfi", "-i", "color=c=red:size=640x360:rate=30" if args.deck_mix else "testsrc2=size=640x360:rate=30",
            "-t", "8" if args.follow or args.deck_mix else "2", "-an", "-c:v", "libx264", "-pix_fmt", "yuv420p", str(clip),
        ], check=True)
        deck_clip = Path(directory) / "deck.mp4"
        if args.deck_mix:
            subprocess.run([
                "ffmpeg", "-n", "-hide_banner", "-loglevel", "error",
                "-f", "lavfi", "-i", "color=c=blue:size=640x360:rate=30",
                "-t", "8", "-an", "-c:v", "libx264", "-pix_fmt", "yuv420p", str(deck_clip),
            ], check=True)
        second_clip = Path(directory) / "déck three 🎵.mp4"
        audio_clip = Path(directory) / "audio-only.mp4"
        if args.deck_mix:
            subprocess.run([
                "ffmpeg", "-n", "-hide_banner", "-loglevel", "error",
                "-f", "lavfi", "-i", "color=c=lime:size=640x360:rate=30",
                "-t", "8", "-an", "-c:v", "libx264", "-pix_fmt", "yuv420p", str(second_clip),
            ], check=True)
            subprocess.run([
                "ffmpeg", "-n", "-hide_banner", "-loglevel", "error",
                "-f", "lavfi", "-i", "sine=frequency=440:sample_rate=44100",
                "-t", "8", "-vn", "-c:a", "aac", str(audio_clip),
            ], check=True)
        os.environ["MIXXX_OSD_PASSWORD"] = secrets.token_hex(24)
        environment = os.environ.copy()
        environment["MIXXX_OSD_PORT"] = "0"
        environment["XDG_CONFIG_HOME"] = str(Path(directory) / "config")
        if args.deck_mix:
            environment["MIXXX_OSD_TEST_FRAME_PROBE"] = "1"
        if args.x11:
            environment.pop("WAYLAND_DISPLAY", None)
            environment.pop("WAYLAND_SOCKET", None)
        advert = Path(directory) / "missing-advert.mp4" if args.missing_advert else clip
        app = subprocess.Popen([
            str(root / "target/debug/mixxx-osd"), "--gui", "--icecast", "--windowed", "--video", str(advert),
            *(["--sync-midi"] if args.sync_midi else []),
            *(["--follow-auto"] if args.follow_auto else ["--follow-deck", "1"] if args.follow else []),
            *(["--auto-video"] if args.deck_mix else []),
        ], env=environment, stdout=subprocess.DEVNULL, stderr=subprocess.PIPE, text=True)
        logs = []
        timed_logs = []
        def read_logs():
            for line in app.stderr:
                logs.append(line)
                timed_logs.append((time.monotonic(), line))
        reader = threading.Thread(target=read_logs, daemon=True)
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

        def exercise_follow():
            address = re.search(r"Position bridge: .* at ALSA (\d+:\d+)\.", "".join(logs))
            assert address, "virtual position port was not created"

            def vlq(value):
                encoded = [value & 127]
                value >>= 7
                while value:
                    encoded.insert(0, (value & 127) | 128)
                    value >>= 7
                return bytes(encoded)

            def packet(sequence, position_ms, playing, deck=1, contribution=10000, loaded=True, source_path="", generation=1):
                data = [0xf0, 0x7d, 77, 88, 79, 83, 68, 3 if args.deck_mix else 2, deck, (1 if loaded else 0) | (2 if playing else 0)]
                for value, count in [(123, 4), (sequence, 4), (position_ms * 2, 5),
                                     (8000 if loaded else 0, 5), (20000, 4), (contribution, 2)]:
                    for _ in range(count):
                        data.append(value & 127)
                        value >>= 7
                if args.deck_mix:
                    for _ in range(4):
                        data.append(generation & 127)
                        generation >>= 7
                    track_id = str(deck).encode() if loaded else b""
                    data.append(len(track_id))
                    data.extend(track_id)
                    encoded = source_path.encode("utf-8") if loaded else b""
                    data.extend([len(encoded) & 127, len(encoded) >> 7])
                    for byte in encoded:
                        data.extend([byte & 127, byte >> 7])
                data.extend([sum(data[1:]) & 127, 0xf7])
                return bytes(data)

            reports = (
                [(1000, False)] * 10
                + [(1000 + i * 50, True) for i in range(20)]
                + [(2500, False)] * 10
                + [(500 + i * 50, True) for i in range(20)]
            )
            track = bytearray(b"\x00\xff\x51\x03\x07\xa1\x20")
            if args.deck_mix:
                reports = [(500 + (index % 80) * 50, True) for index in range(240)]
            for index, (position, playing) in enumerate(reports):
                if args.deck_mix:
                    # Real source files are identified in each timing packet;
                    # the application has no manual assignments.
                    if index < 20: weights = [10000, 0, 0]
                    elif index < 40:
                        weight = (index - 20) * 500
                        weights = [10000 - weight, weight, 0]
                    elif index < 60: weights = [0, 10000, 0]
                    elif index < 80:
                        weight = (index - 60) * 500
                        weights = [0, 10000 - weight, weight]
                    elif index < 100: weights = [0, 0, 10000]
                    elif index < 120:
                        weight = (index - 100) * 500
                        weights = [weight, 0, 10000 - weight]
                    else: weights = [0, 10000, 0]
                    for deck, weight in enumerate(weights, 1):
                        loaded = not (140 <= index < 160 and deck in (2, 3)) and index < 220
                        playing = loaded and not (120 <= index < 140 or 210 <= index < 220)
                        source_path = str(Path(directory) / "audio.mp3") if deck == 1 else str(deck_clip if deck == 2 else second_clip)
                        generation = 1
                        if deck == 2 and index >= 160:
                            source_path = str(audio_clip if index < 180 else second_clip)
                            generation = 2 if index < 180 else 3
                        deck_position = position if loaded else 0
                        if 200 <= index < 220:
                            deck_position = 7500 + (index - 200) * 50
                        message = packet(index + 1, deck_position, playing,
                                         deck, weight, loaded, source_path, generation)
                        # Deliberate input gap proves stale timing gives advert.
                        track.extend(vlq((3000 if index == 120 else 100) if deck == 1 and index else 0))
                        track.extend(b"\xf0" + vlq(len(message) - 1) + message[1:])
                    continue
                handover = args.follow_auto and index >= 40
                message = packet(index + 1, position, playing, contribution=0 if handover else 10000)
                track.extend(vlq(0 if index == 0 else 100))
                track.extend(b"\xf0" + vlq(len(message) - 1) + message[1:])
                if handover:
                    message = packet(index + 1, position + 1000, playing, deck=2)
                    track.extend(b"\x00\xf0" + vlq(len(message) - 1) + message[1:])
            track.extend(b"\x00\xff\x2f\x00")
            midi = Path(directory) / "position-test.mid"
            midi.write_bytes(
                b"MThd" + struct.pack(">IHHH", 6, 0, 1, 1000)
                + b"MTrk" + struct.pack(">I", len(track)) + track
            )
            midi_started = time.monotonic()
            subprocess.run(["aplaymidi", "-p", address.group(1), str(midi)], check=True, timeout=20)
            if args.deck_mix:
                time.sleep(0.6)
                assert sum("Deck video frame rendered" in line for line in logs) >= 2, "automatic deck renderers did not both produce frames"
                blend = [line.strip() for line in logs if "Deck blend " in line]
                assert "Deck blend Mixing." in blend, "detected videos never entered the mix"
                assert "Deck blend Advert." in blend, "finished/unloaded decks did not return to advert"
                assert "Deck blend StaleTiming." in blend, "stale timing did not return to advert"
                probes = [(tuple(map(int, match.group(1).split(","))), float(match.group(2)))
                          for line in logs if (match := re.search(r"Frame probe: rgb=\[([^]]+)\] advert=([0-9.]+)", line))]
                assert probes, "native framebuffer probe did not run"
                assert any(b > 200 and r < 40 and g < 40 for (r, g, b), _ in probes), "deck 2 never actually displayed blue"
                assert any(g > 200 and r < 40 and b < 40 for (r, g, b), _ in probes), "deck 3 never actually displayed green"
                recovered = [tuple(map(int, match.group(1).split(",")))
                             for at, line in timed_logs
                             if midi_started + 10.6 <= at <= midi_started + 11.45
                             and (match := re.search(r"Frame probe: rgb=\[([^]]+)\]", line))]
                assert any(g > 200 and r < 40 and b < 40 for r, g, b in recovered), "deck 2 did not recover after its failed audio-only MP4"
                final_pixels, final_advert = probes[-1]
                assert final_advert > 0.99, "last video weight did not return to advert"
                if not args.missing_advert:
                    assert final_pixels[0] > 200 and final_pixels[1] < 40 and final_pixels[2] < 40, "final output is not the red advert (black-screen regression)"
                    assert any(40 < r < 230 and 40 < b < 230 and g < 40 for (r, g, b), _ in probes), "advert/deck crossfade pixels were not observed"
                else:
                    assert max(final_pixels) < 20, "missing advert should fall back to black/branding"
                assert any(40 < g < 230 and 40 < b < 230 and r < 40 for (r, g, b), _ in probes), "deck/deck crossfade pixels were not observed"
                return
            wait_for(lambda: any("Video follow Stale" in line for line in logs), "stale input holds video")
            assert sum("Video resumed." in line for line in logs) >= 2, "video did not resume with the deck"
            assert sum("Video paused." in line for line in logs) >= 2, "video did not pause/hold with the deck"
            assert any("Video follow Following" in line for line in logs), "video never followed the deck"
            assert not any("Video follow VideoError" in line for line in logs), "native follow error"
            if args.follow_auto:
                assert any("Video follow Following (deck Some(2))" in line for line in logs), "Auto did not hand over to deck 2"

        try:
            marker = "Audience output started" if args.missing_advert else "Video frame rendered"
            wait_for(lambda: any(marker in line for line in logs), "video frame")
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
            if args.follow or args.deck_mix:
                exercise_follow()
            else:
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
            assert settings["video_path"] == str(advert), "Last video path was not saved"
            assert settings["club_night"] == "Club night", "Club-night preference was not saved"
            if args.deck_mix:
                assert all(not deck["video_path"] for deck in settings["deck_videos"])
                assert all("active" not in deck for deck in settings["deck_videos"])
                print("PASS: native framebuffer pixels verify automatic videos, crossfades, failed-source recovery, finish/unload/stale fallback to advert.")
            print("PASS: native video/metadata smoke test, loop and clean shutdown.")
            if args.follow:
                print("PASS: ALSA timing -> GUI controller -> real libmpv pause/play/cue/stale handling.")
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

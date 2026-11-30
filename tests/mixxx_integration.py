#!/usr/bin/env python3
"""Opt-in actual Mixxx -> MIDI metadata (or explicit Icecast) -> OSD, no audio devices."""
import argparse
import ctypes as c
import ctypes.util
import http.client
import base64
import json
import os
from pathlib import Path
import re
import secrets
import shutil
import signal
import socket
import sqlite3
import subprocess
import tempfile
import threading
import time
import xml.etree.ElementTree as ET


ROOT = Path(__file__).resolve().parent.parent
MIXXX = ROOT.parent / "mixxx/build-osd/mixxx"


def midi_name(needle):
    class Info(c.Structure):
        _fields_ = [("version", c.c_int), ("interface", c.c_char_p),
                    ("name", c.c_char_p), ("input", c.c_int),
                    ("output", c.c_int), ("opened", c.c_int)]
    pm = c.CDLL(ctypes.util.find_library("portmidi"))
    pm.Pm_GetDeviceInfo.argtypes = [c.c_int]
    pm.Pm_GetDeviceInfo.restype = c.POINTER(Info)
    assert pm.Pm_Initialize() == 0
    try:
        names = [pm.Pm_GetDeviceInfo(i).contents.name.decode()
                 for i in range(pm.Pm_CountDevices())
                 if pm.Pm_GetDeviceInfo(i).contents.input
                 and needle.encode() in pm.Pm_GetDeviceInfo(i).contents.name]
        assert len(names) == 1, f"Expected one OSD MIDI device: {names}"
        return names[0].replace(" ", "_").replace("/", "_").replace("\\", "_")
    finally:
        pm.Pm_Terminate()


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--icecast", action="store_true", help="test explicit broadcast compatibility instead of the default single MIDI feed")
    args = parser.parse_args()
    assert MIXXX.is_file(), "Build the patched Mixxx first"
    subprocess.run(["cargo", "build", "--locked", "--manifest-path",
                    str(ROOT / "Cargo.toml")], check=True)
    artifacts = ROOT / "target/gui-smoke"
    artifacts.mkdir(exist_ok=True, parents=True)
    with tempfile.TemporaryDirectory(prefix="mixxx-osd-integration-") as temporary:
        directory = Path(temporary)
        os.chmod(directory, 0o700)
        settings = directory / "mixxx"
        controllers = settings / "controllers"
        profiles = settings / "broadcast_profiles"
        controllers.mkdir(parents=True)
        profiles.mkdir()
        clips = []
        for name, color, seconds, title in [
            ("advert", "red", 2, "Advert"),
            ("deck-one", "blue", 12, "Integration Blue Track"),
            ("déck-two-🎵", "lime", 12, "Integration Green Track"),
        ]:
            clip = directory / (name + ".mp4")
            subprocess.run([
                "ffmpeg", "-n", "-hide_banner", "-loglevel", "error",
                "-f", "lavfi", "-i", f"color=c={color}:s=640x360:r=30",
                "-f", "lavfi", "-i", "sine=frequency=440:sample_rate=44100",
                "-t", str(seconds), "-c:v", "libx264", "-pix_fmt", "yuv420p",
                "-c:a", "aac", "-metadata", "artist=OSD Integration Artist",
                "-metadata", "title=" + title, str(clip),
            ], check=True)
            clips.append(clip)
        os.environ["MIXXX_OSD_PASSWORD"] = secrets.token_hex(24)
        environment = os.environ.copy()
        environment.update(MIXXX_OSD_PORT="0",
                           XDG_CONFIG_HOME=str(directory / "config"),
                           MIXXX_OSD_TEST_FRAME_PROBE="1",
                           MIXXX_OSD_TEST_CAPTURE_DIR=str(artifacts))
        endpoint = "OSD Integration " + secrets.token_hex(4)
        environment["MIXXX_OSD_TEST_MIDI_NAME"] = endpoint
        blocked_port = socket.socket()
        blocked_port.bind(("127.0.0.1", 0))
        blocked_port.listen()
        if not args.icecast:
            environment["MIXXX_OSD_PORT"] = str(blocked_port.getsockname()[1])
            environment["MIXXX_OSD_PASSWORD"] = ""
        processes = []
        logs = {"osd": [], "mixxx": []}
        threads = []

        def start(label, command, env):
            process = subprocess.Popen(command, env=env, stdout=subprocess.DEVNULL,
                                       stderr=subprocess.PIPE, text=True)
            processes.append(process)
            def read():
                for line in process.stderr:
                    logs[label].append((time.monotonic(), line))
            thread = threading.Thread(target=read, daemon=True)
            thread.start()
            threads.append(thread)
            return process

        def text(label):
            return "".join(line for _, line in logs[label])

        def wait(predicate, description, timeout=30):
            deadline = time.monotonic() + timeout
            while not predicate():
                assert all(process.poll() is None for process in processes), \
                    "Process exited while waiting for " + description
                assert time.monotonic() < deadline, "Timed out: " + description
                time.sleep(0.1)

        try:
            osd = start("osd", [str(ROOT / "target/debug/mixxx-osd"), "--gui",
                               "--windowed", "--auto-video", "--video", str(clips[0]),
                               *(["--icecast"] if args.icecast else [])],
                        environment)
            wait(lambda: "Video frame rendered" in text("osd"), "OSD advert")
            port = int(re.search(r"Listening on 127\.0\.0\.1:(\d+)", text("osd"))[1]) if args.icecast else None
            name = midi_name(endpoint)
            for filename in ("mixxx-osd-sync.js", "mixxx-osd-sync.midi.xml"):
                shutil.copy2(ROOT / "mixxx" / filename, controllers / filename)
            mapping = ET.parse(controllers / "mixxx-osd-sync.midi.xml")
            ET.SubElement(mapping.find("./controller/scriptfiles"), "file",
                          filename="integration-driver.js", functionprefix="OsdIntegration")
            mapping.write(controllers / "mixxx-osd-sync.midi.xml", encoding="utf-8")
            # Only this disposable mapping drives controls; the installed mapping
            # remains entirely read-only and unchanged.
            (controllers / "integration-driver.js").write_text("""
var OsdIntegration = {timer: 0, started: 0, tickCount: 0};
OsdIntegration.init = function () {
    console.log("OSD_INTEGRATION_DRIVER_READY");
    engine.setValue("[Master]", "volume", 0);
    engine.setValue("[Channel1]", "orientation", 0);
    engine.setValue("[Channel2]", "orientation", 2);
    engine.setValue("[Channel1]", "volume", 1);
    engine.setValue("[Channel2]", "volume", 1);
    engine.setValue("[Master]", "crossfader", -1);
    OsdIntegration.timer = engine.beginTimer(100, function () {
        var first = engine.getTrackFileInfo("[Channel1]");
        var second = engine.getTrackFileInfo("[Channel2]");
        if (!OsdIntegration.started) {
            if (!first.path || !second.path ||
                !engine.getValue("[Channel1]", "track_loaded") ||
                !engine.getValue("[Channel2]", "track_loaded")) { return; }
            OsdIntegration.started = Date.now();
            engine.setValue("[Shoutcast]", "enabled", OSD_ICECAST_TEST ? 1 : 0);
            engine.setValue("[Channel1]", "play", 1);
            console.log("OSD_INTEGRATION_STARTED " + JSON.stringify([first, second]));
        }
        var elapsed = (Date.now() - OsdIntegration.started) / 1000;
        if (elapsed >= 1 && elapsed < 1.2) { engine.setValue("[Channel2]", "play", 1); }
        if (elapsed >= 4 && elapsed <= 6) {
            engine.setValue("[Master]", "crossfader", Math.min(1, elapsed - 5));
        }
        if (elapsed >= 6) { engine.setValue("[Master]", "crossfader", 1); }
        if (elapsed >= 7 && first.path) {
            engine.setValue("[Channel1]", "play", 0);
            engine.setValue("[Channel1]", "eject", 1);
        }
        if (++OsdIntegration.tickCount % 10 === 0) {
            console.log("OSD_INTEGRATION_STATE " + JSON.stringify({
                elapsed: elapsed, first: first, second: second,
                playing: engine.getValue("[Channel2]", "play"),
                broadcasting: engine.getValue("[Shoutcast]", "enabled"),
                tags: engine.getTrackMetadata("[Channel2]"),
                position: engine.getValue("[Channel2]", "playposition")
            }));
        }
        if (elapsed >= 15 && second.path) {
            engine.setValue("[Channel2]", "play", 0);
            engine.setValue("[Channel2]", "eject", 1);
        }
        if (elapsed >= 17) {
            console.log("OSD_INTEGRATION_DONE");
            engine.stopTimer(OsdIntegration.timer);
            OsdIntegration.timer = 0;
        }
    });
};
OsdIntegration.shutdown = function () {
    if (OsdIntegration.timer) { engine.stopTimer(OsdIntegration.timer); }
};
""".replace("var OsdIntegration =", "var OSD_ICECAST_TEST = " + str(args.icecast).lower() + ";\nvar OsdIntegration ="))
            (settings / "soundconfig.xml").write_text(
                '<SoundManagerConfig api="None" samplerate="44100" latency="5" '
                'sync_buffers="2" force_network_clock="1" deck_count="2"/>')
            (settings / "mixxx.cfg").write_text(
                f"[Config]\nVersion 2.5.7\n[Controller]\n{name} 1\n"
                f"[ControllerPreset]\n{name} mixxx-osd-sync.midi.xml\n"
                "[Library]\nRescanOnStartup 0\n[Shoutcast]\nenabled 0\n"
                "[Controls]\nPreventLoadToPlayingDeck 1\n"
                "[Waveform]\nWaveformType 0\n")
            # Create a fresh, disposable upstream-schema library with one root.
            # This avoids Mixxx's blocking first-run directory chooser offscreen.
            schema = ET.parse(ROOT.parent / "mixxx/res/schema.xml")
            library_root = directory / "empty-library-root"
            library_root.mkdir()
            with sqlite3.connect(settings / "mixxxdb.sqlite") as database:
                database.create_collation("LOCALECOMPARE", lambda a, b: (a > b) - (a < b))
                for revision in schema.getroot().findall("revision"):
                    database.executescript("".join(revision.find("sql").itertext()))
                version = max(int(revision.get("version")) for revision in schema.getroot())
                for key in ("mixxx.schema.version", "mixxx.schema.last_used_version",
                            "mixxx.schema.min_compatible_version"):
                    database.execute("INSERT OR REPLACE INTO settings(name, value) VALUES (?, ?)",
                                     (key, str(version)))
                database.execute("INSERT INTO directories(directory) VALUES (?)", (str(library_root),))
            if args.icecast:
                profile = ET.Element("BroadcastProfile")
                values = {
                    "ProfileName": "OSD Integration", "SecureCredentialsStorage": 0,
                    "Enabled": 1, "Host": "127.0.0.1", "Port": port,
                    "Servertype": "Icecast2", "Login": "source",
                    "Password": os.environ["MIXXX_OSD_PASSWORD"], "Mountpoint": "/mixxx-osd",
                    "Format": "OggVorbis", "Bitrate": 64, "Channels": 2,
                    "EnableMetadata": 0, "MetadataCharset": "UTF-8",
                    "MetadataFormat": "$artist - $title", "OggDynamicUpdate": 1,
                    "StreamName": "OSD Integration", "StreamDesc": "Disposable local test",
                    "StreamGenre": "Test", "StreamPublic": 0, "EnableReconnect": 1,
                    "LimitReconnects": 1, "MaximumRetries": 3,
                    "NoDelayFirstReconnect": 1, "ReconnectFirstDelay": 0, "ReconnectPeriod": 1,
                }
                for key, value in values.items():
                    ET.SubElement(profile, key).text = str(value)
                profile_file = profiles / "Integration.bcp.xml"
                profile_file.write_bytes(b'<!DOCTYPE broadcastprofile>\n' + ET.tostring(profile))
                os.chmod(profile_file, 0o600)
            mixxx_environment = environment.copy()
            mixxx_environment.update(QT_QPA_PLATFORM="offscreen", PULSE_SERVER="unix:/nonexistent",
                                     JACK_NO_START_SERVER="1")
            mixxx = start("mixxx", [
                str(MIXXX), "--settings-path", str(settings), "--resource-path",
                str(ROOT.parent / "mixxx/res"), "--log-level", "debug",
                str(clips[1]), str(clips[2]),
            ], mixxx_environment)
            wait(lambda: "OSD_INTEGRATION_DRIVER_READY" in text("mixxx"),
                 "current mapping and isolated test driver")
            metadata = []
            authorization = "Basic " + base64.b64encode(
                ("source:" + os.environ["MIXXX_OSD_PASSWORD"]).encode()).decode()
            def finished():
                if not args.icecast:
                    return "OSD_INTEGRATION_DONE" in text("mixxx")
                connection = http.client.HTTPConnection("127.0.0.1", port, timeout=2)
                try:
                    connection.request("GET", "/status-json.xsl",
                                       headers={"Authorization": authorization})
                    response = connection.getresponse()
                    assert response.status == 200
                    source = json.loads(response.read())["icestats"]["source"]
                    if source:
                        metadata.append(source)
                finally:
                    connection.close()
                return "OSD_INTEGRATION_DONE" in text("mixxx")
            wait(finished,
                 "actual deck playback and empty-deck completion", timeout=50)
            time.sleep(1)
            assert "Deck blend Mixing." in text("osd"), "actual MIDI did not select video"
            assert "Deck blend Advert." in text("osd"), "ended decks did not select advert"
            probes = [tuple(map(int, match.group(1).split(",")))
                      for _, line in logs["osd"]
                      if (match := re.search(r"Frame probe: rgb=\[([^]]+)\]", line))]
            assert any(b > 200 and r < 40 and g < 40 for r, g, b in probes), "blue video missing"
            assert any(g > 200 and r < 40 and b < 40 for r, g, b in probes), "green video missing"
            assert probes[-1][0] > 200 and max(probes[-1][1:]) < 40, "final advert missing"
            assert any(r < 40 and 40 < g < 230 and 40 < b < 230 for r, g, b in probes), "actual mixer crossfade pixels missing"
            started_at = next(at for at, line in logs["mixxx"] if "OSD_INTEGRATION_STARTED " in line)
            before_unload = [tuple(map(int, match.group(1).split(",")))
                             for at, line in logs["osd"]
                             if started_at + 13.8 < at < started_at + 14.8
                             and (match := re.search(r"Frame probe: rgb=\[([^]]+)\]", line))]
            assert any(r > 200 and g < 40 and b < 40 for r, g, b in before_unload), "natural EOF did not restore advert before manual unload"
            states = [json.loads(line.split("OSD_INTEGRATION_STATE ", 1)[1])
                      for _, line in logs["mixxx"] if "OSD_INTEGRATION_STATE " in line]
            assert any(state["position"] > 0.5 for state in states), "real playhead did not advance"
            assert any(state["elapsed"] > 13.5 and not state["playing"] for state in states), "natural EOF not observed"
            for title in ("Integration Blue Track", "Integration Green Track"):
                if args.icecast:
                    assert any(source.get("title") == title and source.get("artist") == "OSD Integration Artist"
                               for source in metadata), "actual broadcast metadata missing: " + title
                assert any(f'title="{title}"' in line and
                           int(re.search(r"white_pixels=(\d+)", line)[1]) > 500
                           for _, line in logs["osd"] if line.startswith("Overlay probe:")), \
                    "OSD text was not rendered: " + title
            print("PASS: patched Mixxx native playback -> current mapping -> actual MIDI -> OSD video and advert recovery.")
            if args.icecast:
                print("PASS: explicit legacy Icecast captions still render from actual Mixxx broadcasting.")
            else:
                assert all(not state["broadcasting"] for state in states), "broadcasting was enabled"
                assert "Listening on" not in text("osd")
                assert "Icecast disabled" in text("osd")
                assert not list((directory / "config").rglob("source-password")), "MIDI mode created a broadcast credential"
                assert any('artist="OSD Integration Artist"' in line and 'metadata_deck=Some(' in line
                           for _, line in logs["osd"]), "native MIDI artist/deck caption missing"
                final_overlay = [line for _, line in logs["osd"] if line.startswith("Overlay probe:")][-1]
                assert 'title=""' in final_overlay, "ended decks left an obsolete track caption"
                print("PASS: actual MIDI metadata renders with broadcasting disabled, no receiver/credential, and occupied Icecast port; EOF clears captions.")
            # Preserve sanitized diagnostics only; never copy settings/credentials.
        finally:
            for process in reversed(processes):
                if process.poll() is None:
                    process.send_signal(signal.SIGINT if process is processes[0] else signal.SIGTERM)
                    try:
                        process.wait(timeout=10)
                    except subprocess.TimeoutExpired:
                        process.kill()
                        process.wait(timeout=5)
            for thread in threads:
                thread.join(timeout=2)
            blocked_port.close()
            for label in logs:
                credential = os.environ["MIXXX_OSD_PASSWORD"]
                encoded = base64.b64encode(("source:" + credential).encode()).decode()
                sanitized = text(label).replace(credential, "[redacted]").replace(encoded, "[redacted]")
                (artifacts / ("actual-mixxx-" + ("icecast-" if args.icecast else "midi-") + label + ".log")).write_text(sanitized)


if __name__ == "__main__":
    main()

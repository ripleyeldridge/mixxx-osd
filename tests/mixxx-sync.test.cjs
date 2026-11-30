const assert = require("node:assert/strict");
const fs = require("node:fs");
const path = require("node:path");
const test = require("node:test");
const vm = require("node:vm");

function bridge(identity = null, afterRead = null, tags = null) {
    const messages = [];
    const controls = {
        track_loaded: 1, duration: 120, playposition: 0.5, play: 1,
        rate: 0, rateRange: 0.08, rate_dir: 1, reverse: 0,
        volume: 1, orientation: 1, crossfader: 0,
    };
    let timer;
    let stopped = false;
    const math = Object.create(Math);
    math.random = () => 123 / 268435456;
    const context = {
        Math: math,
        Number,
        engine: {
            getValue(group, key) {
                if (group === "[App]" && key === "num_decks") return 2;
                if (group === "[Master]" && key === "crossfader") return controls.crossfader;
                if (group === "[Channel1]") {
                    assert.ok(key in controls, "unexpected control: " + key);
                    return controls[key];
                }
                assert.equal(group, "[Channel2]");
                assert.equal(key, "track_loaded");
                return 0;
            },
            setValue() { assert.fail("mapping must never modify Mixxx controls"); },
            beginTimer(interval, callback) {
                assert.equal(interval, 50);
                timer = callback;
                return 1;
            },
            stopTimer(id) { assert.equal(id, 1); stopped = true; },
        },
        midi: {
            sendSysexMsg(bytes, length) {
                assert.equal(bytes.length, length);
                if (!identity) assert.equal(length, 36);
                messages.push(Array.from(bytes));
            },
        },
    };
    if (identity) {
        let reads = 0;
        context.engine.getTrackFileInfo = (group) => {
            if (afterRead) afterRead(++reads, identity);
            return group === "[Channel1]" ? {...identity}
                : {path: "", trackId: "", generation: 0};
        };
    }
        if (tags) {
            context.engine.getTrackMetadata = (group) => ({
                ...context.engine.getTrackFileInfo(group),
                ...(group === "[Channel1]" ? tags : {artist: "", title: "", album: "", year: ""}),
            });
        }
    vm.createContext(context);
    vm.runInContext(fs.readFileSync(path.join(__dirname, "../mixxx/mixxx-osd-sync.js"), "utf8"), context);
    context.MixxxOsdSync.init();
    return { messages, controls, tick: () => timer(), shutdown: () => context.MixxxOsdSync.shutdown(), stopped: () => stopped };
}

function signed(bytes) {
    const value = bytes.reduceRight((value, byte) => value * 128 + byte, 0);
    return value % 2 ? -(value + 1) / 2 : value / 2;
}

test("encodes the same golden report as Rust and clears disabled decks", () => {
    const mapping = bridge();
    const golden = JSON.parse(fs.readFileSync(path.join(__dirname, "fixtures/position-v2.json"), "utf8"));
    assert.deepEqual(mapping.messages[0], golden);
    assert.equal(mapping.messages.length, 4);
    for (const message of mapping.messages.slice(1)) assert.equal(message[9], 0);
});

function metadataStrings(message) {
    let cursor = 39 + message[38];
    const values = [];
    for (let field = 0; field < 5; field++) {
        const length = message[cursor] + message[cursor + 1] * 128;
        cursor += 2;
        const bytes = [];
        for (let i = 0; i < length; i++) {
            bytes.push(message[cursor] | (message[cursor + 1] << 7));
            cursor += 2;
        }
        values.push(Buffer.from(bytes).toString("utf8"));
    }
    assert.equal(cursor, message.length - 2);
    return values;
}

test("v4 carries Unicode track tags independently of stable video identity", () => {
    const identity = {path: "/Music Videos/日本語 🎵.mp4", trackId: "1234", generation: 7};
    const tags = {artist: "Björk 日本語", title: "Canción 'live' 🎵", album: "Álbum / 世界", year: "2026-11-30"};
    const mapping = bridge(identity, null, tags);
    const golden = JSON.parse(fs.readFileSync(path.join(__dirname, "fixtures/position-v4.json"), "utf8"));
    assert.deepEqual(mapping.messages[0], golden);
    assert.deepEqual(metadataStrings(golden), [identity.path, tags.artist, tags.title, tags.album, tags.year]);
    tags.title = "Edited while playing";
    mapping.tick();
    assert.deepEqual(mapping.messages[4].slice(34, 39 + identity.trackId.length), golden.slice(34, 39 + identity.trackId.length));
    assert.equal(metadataStrings(mapping.messages[4])[2], tags.title);
    mapping.controls.track_loaded = 0;
    mapping.tick();
    assert.deepEqual(metadataStrings(mapping.messages[8]), ["", "", "", "", ""]);
});

test("v4 bounds UTF-8 tags and removes controls without disrupting timing", () => {
    const tags = {artist: " Artist\nName\u0000 ", title: "🎵".repeat(400), album: "\ud800", year: "2026"};
    const mapping = bridge({path: "/video.mp4", trackId: "1", generation: 1}, null, tags);
    const values = metadataStrings(mapping.messages[0]);
    assert.equal(mapping.messages[0][7], 4);
    assert.equal(values[1], "Artist Name");
    assert.equal(Buffer.byteLength(values[2], "utf8"), 1024);
    assert.ok(!values[2].includes("\ufffd"));
    assert.equal(values[3], "");
    assert.equal(mapping.messages[0][9], 3);
});

test("v3 identity matches Rust golden packet with Unicode/spaces and stable title edits", () => {
    const identity = {path: "/Music Videos/日本語 🎵.mp4", trackId: "1234", generation: 7};
    const mapping = bridge(identity);
    const golden = JSON.parse(fs.readFileSync(path.join(__dirname, "fixtures/position-v3.json"), "utf8"));
    assert.deepEqual(mapping.messages[0], golden);
    assert.equal(mapping.messages[1][7], 3);
    mapping.controls.title = "Edited title unrelated to identity";
    mapping.tick();
    // Only sequence and checksum change; the complete identity stays stable.
    assert.deepEqual(mapping.messages[4].slice(34, -2), mapping.messages[0].slice(34, -2));
    identity.generation++;
    mapping.tick();
    assert.notDeepEqual(mapping.messages[8].slice(34, 38), mapping.messages[0].slice(34, 38));
});

test("does not combine a replaced file with old timing", () => {
    const identity = {path: "/first.mp4", trackId: "1", generation: 1};
    const mapping = bridge(identity, (read, current) => {
        if (read === 2) { current.path = "/second.mp4"; current.generation++; }
    });
    assert.equal(mapping.messages.length, 3);
    assert.ok(mapping.messages.every(message => message[8] !== 1));
    mapping.tick();
    assert.equal(mapping.messages[3][8], 1);
});

test("unloaded files clear identity and oversized paths are not transmitted", () => {
    const identity = {path: "/track.mp4", trackId: "42", generation: 1};
    const mapping = bridge(identity);
    mapping.controls.track_loaded = 0;
    mapping.tick();
    assert.equal(mapping.messages[4][9], 0);
    assert.equal(mapping.messages[4].length, 43);
    mapping.controls.track_loaded = 1;
    identity.path = "/" + "x".repeat(4096);
    const previous = mapping.messages.length;
    mapping.tick();
    assert.equal(mapping.messages.length, previous + 3);
});

test("mixer weight excludes a crossfaded-out or closed-fader deck", () => {
    const mapping = bridge();
    mapping.controls.orientation = 0;
    mapping.controls.crossfader = 1;
    mapping.tick();
    assert.deepEqual(mapping.messages[4].slice(32, 34), [0, 0]);
    mapping.controls.orientation = 1;
    mapping.controls.volume = 0;
    mapping.tick();
    assert.deepEqual(mapping.messages[8].slice(32, 34), [0, 0]);
});

test("reports pauses and backward cue jumps from actual controls", () => {
    const mapping = bridge();
    mapping.controls.play = 0;
    mapping.controls.playposition = 0.1;
    mapping.tick();
    const message = mapping.messages[4];
    assert.equal(message[9], 1);
    assert.equal(signed(message.slice(18, 23)), 12000);
});

test("preserves pre-roll and nominal reverse rate", () => {
    const mapping = bridge();
    mapping.controls.playposition = -0.01;
    mapping.controls.rate = 0.25;
    mapping.controls.reverse = 1;
    mapping.tick();
    assert.equal(signed(mapping.messages[4].slice(18, 23)), -1200);
    assert.equal(signed(mapping.messages[4].slice(28, 32)), -10200);
});

test("shutdown stops the timer without pretending the deck is unloaded", () => {
    const mapping = bridge();
    const count = mapping.messages.length;
    mapping.shutdown();
    assert.equal(mapping.stopped(), true);
    assert.equal(mapping.messages.length, count);
});

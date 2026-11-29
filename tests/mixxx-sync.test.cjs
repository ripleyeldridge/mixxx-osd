const assert = require("node:assert/strict");
const fs = require("node:fs");
const path = require("node:path");
const test = require("node:test");
const vm = require("node:vm");

function bridge() {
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
                assert.equal(length, 36);
                messages.push(Array.from(bytes));
            },
        },
    };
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

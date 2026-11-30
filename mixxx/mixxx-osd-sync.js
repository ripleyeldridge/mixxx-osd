/* global engine, midi */
// Read-only transport telemetry. Never writes Mixxx controls or audio settings.
var MixxxOsdSync = {};
MixxxOsdSync.timer = 0;
MixxxOsdSync.session = 0;
MixxxOsdSync.sequence = 0;

MixxxOsdSync.utf8 = function (text) {
    var encoded = encodeURIComponent(text);
    var bytes = [];
    for (var i = 0; i < encoded.length; i++) {
        if (encoded[i] === "%") {
            bytes.push(parseInt(encoded.substr(i + 1, 2), 16));
            i += 2;
        } else {
            bytes.push(encoded.charCodeAt(i));
        }
    }
    return bytes;
};

MixxxOsdSync.metadataBytes = function (text) {
    if (typeof text !== "string") { return []; }
    // Bound work before encoding and never split a UTF-16 surrogate pair.
    text = text.slice(0, 4096);
    var last = text.charCodeAt(text.length - 1);
    if (last >= 0xd800 && last <= 0xdbff) { text = text.slice(0, -1); }
    text = text.replace(/[\u0000-\u001f\u007f-\u009f]/g, " ").trim();
    var bytes;
    try { bytes = MixxxOsdSync.utf8(text); } catch (error) { return []; }
    var end = Math.min(1024, bytes.length);
    while (end < bytes.length && (bytes[end] & 0xc0) === 0x80) { end--; }
    return bytes.slice(0, end);
};

MixxxOsdSync.unsigned = function (bytes, value, count) {
    for (var i = 0; i < count; i++) {
        bytes.push(value % 128);
        value = Math.floor(value / 128);
    }
};

MixxxOsdSync.signed = function (bytes, value, count) {
    MixxxOsdSync.unsigned(bytes, value < 0 ? -value * 2 - 1 : value * 2, count);
};

MixxxOsdSync.sendDeck = function (deck, enabled) {
    var group = "[Channel" + deck + "]";
    var supportsMetadata = typeof engine.getTrackMetadata === "function";
    var supportsIdentity = supportsMetadata || typeof engine.getTrackFileInfo === "function";
    var readInfo = function () {
        return supportsMetadata ? engine.getTrackMetadata(group) : engine.getTrackFileInfo(group);
    };
    var info = supportsIdentity && enabled ? readInfo()
        : {path: "", trackId: "", generation: 0};
    var loaded = enabled && engine.getValue(group, "track_loaded") > 0;
    var duration = loaded ? Math.round(engine.getValue(group, "duration") * 1000) : 0;
    if (!Number.isFinite(duration) || duration <= 0 || duration > 86400000) {
        loaded = false;
        duration = 0;
    }
    var playing = loaded && engine.getValue(group, "play") > 0;
    var position = loaded ? Math.round(engine.getValue(group, "playposition") * duration) : 0;
    var rate = loaded ? 1 + engine.getValue(group, "rate")
        * engine.getValue(group, "rateRange") * engine.getValue(group, "rate_dir") : 1;
    if (loaded && engine.getValue(group, "reverse") > 0) {
        rate = -rate;
    }
    rate = Math.round(rate * 10000);
    if (!Number.isFinite(position) || position < -duration || position > duration * 2
        || !Number.isFinite(rate) || Math.abs(rate) > 80000) {
        return;
    }
    var contribution = 0;
    if (loaded) {
        var volume = engine.getValue(group, "volume");
        var orientation = engine.getValue(group, "orientation");
        var crossfader = engine.getValue("[Master]", "crossfader");
        var crossGain = orientation === 0 ? (1 - crossfader) / 2
            : orientation === 2 ? (1 + crossfader) / 2 : 1;
        if (Number.isFinite(volume) && Number.isFinite(crossGain)) {
            contribution = Math.round(Math.max(0, Math.min(1, volume * crossGain)) * 10000);
        }
    }
    if (supportsIdentity && enabled) {
        var after = readInfo();
        if (info.path !== after.path || info.trackId !== after.trackId
            || info.generation !== after.generation) {
            return; // Never associate one track's timing with another file.
        }
    }
    var path = supportsIdentity && loaded ? info.path : "";
    var trackId = supportsIdentity && loaded ? info.trackId : "";
    var pathBytes = [];
    if (supportsIdentity) {
        if (typeof path !== "string" || (loaded && path[0] !== "/")
            || path.indexOf("\u0000") !== -1 || typeof trackId !== "string"
            || !/^[0-9]{0,20}$/.test(trackId) || !Number.isInteger(info.generation)
            || info.generation < 0 || info.generation > 268435455) {
            return;
        }
        try { pathBytes = MixxxOsdSync.utf8(path); } catch (error) { return; }
        if (pathBytes.length > 4096) { return; }
    }
    var bytes = [0xf0, 0x7d, 0x4d, 0x58, 0x4f, 0x53, 0x44, supportsMetadata ? 4 : supportsIdentity ? 3 : 2, deck,
        (loaded ? 1 : 0) + (playing ? 2 : 0)];
    MixxxOsdSync.unsigned(bytes, MixxxOsdSync.session, 4);
    MixxxOsdSync.unsigned(bytes, MixxxOsdSync.sequence, 4);
    MixxxOsdSync.signed(bytes, position, 5);
    MixxxOsdSync.unsigned(bytes, duration, 5);
    MixxxOsdSync.signed(bytes, rate, 4);
    MixxxOsdSync.unsigned(bytes, contribution, 2);
    if (supportsIdentity) {
        MixxxOsdSync.unsigned(bytes, info.generation, 4);
        bytes.push(trackId.length);
        for (var n = 0; n < trackId.length; n++) { bytes.push(trackId.charCodeAt(n)); }
        MixxxOsdSync.unsigned(bytes, pathBytes.length, 2);
        for (var p = 0; p < pathBytes.length; p++) {
            bytes.push(pathBytes[p] & 127, pathBytes[p] >> 7);
        }
    }
    if (supportsMetadata) {
        var fields = ["artist", "title", "album", "year"];
        for (var f = 0; f < fields.length; f++) {
            var metadata = MixxxOsdSync.metadataBytes(loaded ? info[fields[f]] : "");
            MixxxOsdSync.unsigned(bytes, metadata.length, 2);
            for (var b = 0; b < metadata.length; b++) {
                bytes.push(metadata[b] & 127, metadata[b] >> 7);
            }
        }
    }
    var checksum = 0;
    for (var i = 1; i < bytes.length; i++) {
        checksum = (checksum + bytes[i]) % 128;
    }
    bytes.push(checksum, 0xf7);
    midi.sendSysexMsg(bytes, bytes.length);
};

MixxxOsdSync.tick = function () {
    MixxxOsdSync.sequence = (MixxxOsdSync.sequence + 1) % 268435456;
    var decks = engine.getValue("[App]", "num_decks");
    if (!Number.isFinite(decks) || decks < 1) {
        decks = 2;
    }
    for (var deck = 1; deck <= 4; deck++) {
        MixxxOsdSync.sendDeck(deck, deck <= decks);
    }
};

MixxxOsdSync.init = function () {
    MixxxOsdSync.shutdown();
    MixxxOsdSync.session = Math.floor(Math.random() * 268435456);
    MixxxOsdSync.sequence = 0;
    MixxxOsdSync.tick();
    MixxxOsdSync.timer = engine.beginTimer(50, MixxxOsdSync.tick);
};

MixxxOsdSync.shutdown = function () {
    if (MixxxOsdSync.timer) {
        engine.stopTimer(MixxxOsdSync.timer);
        MixxxOsdSync.timer = 0;
    }
    // No synthetic pause/unload: the receiver marks the last report stale.
};

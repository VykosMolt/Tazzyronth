package dev.tazzyronth.ipc;

import com.google.gson.JsonObject;

/**
 * Push event streamed from the Rust {@code tazzyronth} daemon over NDJSON IPC.
 */
public record MultiIpcEvent(String topic, long seq, long tsMs, JsonObject data) {
}

// SPDX-License-Identifier: EUPL-1.2
// A click holds the current view until the adapter publishes a new one.
// The adapter also gates both buttons while it waits for the server echo.
export function audioPendingTimeout(expire) {
  const timer = setTimeout(expire, 2000);
  return () => clearTimeout(timer);
}

export function audioPending(voice) {
  return {
    server: voice.server_id,
    connection: voice.connection_generation,
    channel: voice.channel_id,
    generation: voice.voice_generation,
  };
}

export function audioPendingSettled(pending, voice) {
  return !voice || voice.settling === undefined ||
    voice.server_id !== pending.server ||
    voice.connection_generation !== pending.connection ||
    voice.channel_id !== pending.channel ||
    voice.voice_generation !== pending.generation;
}

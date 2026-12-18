// SPDX-License-Identifier: EUPL-1.2
import test from "node:test";
import assert from "node:assert/strict";
import {audioPending, audioPendingSettled, audioPendingTimeout} from "./audio-pending.js";

const voice = {server_id: "a", connection_generation: "2", channel_id: 0, voice_generation: "7", settling: false};

test("a toggle waits for a new view on its route", () => {
  const pending = audioPending(voice);
  assert.equal(audioPendingSettled(pending, voice), false);
  assert.equal(audioPendingSettled(pending, {...voice, settling: true}), false);
  assert.equal(audioPendingSettled(pending, {...voice, voice_generation: "8"}), true);
});

test("reconnecting or moving ends the old toggle even with a matching voice generation", () => {
  const pending = audioPending(voice);
  for (const change of [{server_id: "b"}, {connection_generation: "3"}, {channel_id: 1}]) {
    assert.equal(audioPendingSettled(pending, {...voice, ...change}), true);
  }
  assert.equal(audioPendingSettled(pending, null), true);
});

test("older adapters settle on the next view", () => {
  assert.equal(audioPendingSettled(audioPending(voice), {...voice, settling: undefined}), true);
});

test("a quiet route releases its toggle and a replaced timer stays cancelled", t => {
  t.mock.timers.enable({apis: ["setTimeout"]});
  const expired = [];
  const cancel = audioPendingTimeout(() => expired.push("old"));
  cancel();
  audioPendingTimeout(() => expired.push("current"));
  t.mock.timers.tick(1999);
  assert.deepEqual(expired, []);
  t.mock.timers.tick(1);
  assert.deepEqual(expired, ["current"]);
});

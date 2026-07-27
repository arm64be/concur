import assert from "node:assert/strict";
import test from "node:test";
import { environmentContext } from "@concur/protocol";

test("environmentContext mirrors Codex multi-environment context", () => {
  const context = environmentContext("studio", {
    deviceId: "device-1",
    cwd: "/projects/example",
    shell: "zsh",
    hostname: "studio-box",
    os: "linux",
    arch: "x64",
    currentDate: "2026-07-27",
    timezone: "Europe/Prague",
  });
  assert.match(context, /<environment id="studio">/);
  assert.match(context, /<cwd>\/projects\/example<\/cwd>/);
  assert.match(context, /<permission_profile type="disabled">/);
  assert.doesNotMatch(context, /<access>/);
});

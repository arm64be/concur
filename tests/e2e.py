#!/usr/bin/env python3
"""Black-box Rust server/agent test using only Python's standard library."""

import base64
import hashlib
import json
import os
import pathlib
import socket
import subprocess
import tempfile
import time
import urllib.error
import urllib.parse
import urllib.request

ROOT = pathlib.Path(__file__).resolve().parents[1]
API_KEY = "cc_test_concur_key"


class NoRedirect(urllib.request.HTTPRedirectHandler):
    def redirect_request(self, request, file, code, message, headers, new_url):
        return None


def post(url, fields, headers=None):
    data = urllib.parse.urlencode(fields).encode()
    request = urllib.request.Request(url, data=data, headers=headers or {"content-type": "application/x-www-form-urlencoded"})
    return urllib.request.urlopen(request)


def main():
    with socket.socket() as probe:
        probe.bind(("127.0.0.1", 0))
        port = probe.getsockname()[1]
    base = f"http://127.0.0.1:{port}"
    with tempfile.TemporaryDirectory(prefix="concur-rust-e2e-") as temporary:
        temp = pathlib.Path(temporary)
        xdg_root = temp / "xdg"
        config_dir = xdg_root / "concur"
        config_dir.mkdir(parents=True)
        server_config = config_dir / "server.toml"
        agent_config = config_dir / "agent.toml"
        workdir = temp / "workspace"
        workdir.mkdir()
        server_config.write_text(f'''[server]\nbind = "127.0.0.1:{port}"\npublic_base_url = "{base}"\n[auth]\nuser_id = "test-user"\napi_key_sha256 = "{hashlib.sha256(API_KEY.encode()).hexdigest()}"\n''')
        agent_config.write_text(f'''[agent]\nserver_url = "{base}"\napi_key = "{API_KEY}"\ndefault_workdir = {json.dumps(str(workdir))}\nshell = "/bin/sh"\ninformed_consent = true\n''')
        environment = os.environ.copy()
        environment.pop("XDG_CONFIG_HOME", None)
        environment.pop("XDG_CONFIG_DIRS", None)
        environment["XDG_CONFIG_DIR"] = str(xdg_root)
        environment["HOME"] = str(temp / "home")
        server = subprocess.Popen([ROOT / "target/debug/concur-server"], env=environment, stdout=subprocess.PIPE, stderr=subprocess.STDOUT, text=True)
        agent = None
        try:
            for _ in range(100):
                try:
                    if urllib.request.urlopen(base + "/healthz").status == 200:
                        break
                except urllib.error.URLError:
                    time.sleep(0.05)
            else:
                raise RuntimeError("server did not become healthy")
            agent = subprocess.Popen([ROOT / "target/debug/concur-agent"], env=environment, stdout=subprocess.PIPE, stderr=subprocess.STDOUT, text=True)
            enrollment_line = agent.stdout.readline().strip()
            assert enrollment_line.startswith("Enrollment URL: "), enrollment_line
            enrollment_url = enrollment_line.split(": ", 1)[1]
            pairing_line = agent.stdout.readline().strip()
            assert pairing_line.startswith("Device code: "), pairing_line
            pairing_code = pairing_line.split(": ", 1)[1]
            assert urllib.parse.parse_qs(urllib.parse.urlparse(enrollment_url).query)["code"] == [pairing_code]
            enrollment = post(base + "/pair", {"code": pairing_code, "alias": "workstation", "api_key": API_KEY})
            assert b"Machine enrolled" in enrollment.read()
            verifier = "concur-rust-e2e-pkce-verifier-12345678901234567890"
            challenge = base64.urlsafe_b64encode(hashlib.sha256(verifier.encode()).digest()).rstrip(b"=").decode()
            redirect = "http://localhost:9999/callback"
            resource = base + "/mcp"
            fields = {"client_id": "test-client", "redirect_uri": redirect, "state": "s", "code_challenge": challenge, "code_challenge_method": "S256", "resource": resource, "api_key": API_KEY}
            opener = urllib.request.build_opener(NoRedirect)
            try:
                opener.open(urllib.request.Request(base + "/oauth/authorize", data=urllib.parse.urlencode(fields).encode(), headers={"content-type": "application/x-www-form-urlencoded"}))
            except urllib.error.HTTPError as response:
                assert response.code == 303
                code = urllib.parse.parse_qs(urllib.parse.urlparse(response.headers["location"]).query)["code"][0]
            token = json.load(post(base + "/oauth/token", {"grant_type": "authorization_code", "code": code, "redirect_uri": redirect, "code_verifier": verifier, "resource": resource}))["access_token"]
            counter = 0
            def rpc(method, params):
                nonlocal counter
                counter += 1
                request = urllib.request.Request(base + "/mcp", data=json.dumps({"jsonrpc": "2.0", "id": counter, "method": method, "params": params}).encode(), headers={"content-type": "application/json", "authorization": "Bearer " + token})
                response = json.load(urllib.request.urlopen(request))
                assert "error" not in response, response
                return response["result"]
            rpc("initialize", {"protocolVersion": "2025-06-18", "capabilities": {}, "clientInfo": {"name": "test", "version": "1"}})
            tools = rpc("tools/list", {})["tools"]
            assert all(tool["securitySchemes"] == [{"type": "oauth2", "scopes": ["concur.full_access"]}] for tool in tools)
            assert all("openWorldHint" in tool["annotations"] for tool in tools)
            definitions = {tool["name"]: tool for tool in tools}
            assert definitions["concur_open_machine"]["annotations"]["readOnlyHint"] is True
            assert definitions["concur_apply_patch"]["annotations"]["openWorldHint"] is False
            assert definitions["concur_exec_command"]["annotations"]["openWorldHint"] is True
            assert definitions["concur_exec_command"]["outputSchema"] == definitions["concur_write_stdin"]["outputSchema"]
            assert definitions["concur_exec_command"]["outputSchema"]["required"] == ["wall_time_seconds", "output"]
            opened = rpc("tools/call", {"name": "concur_open_machine", "arguments": {"device": "workstation", "alias": "studio"}})
            opened_json = json.dumps(opened)
            assert "environment_context" in opened_json
            connection_id = opened["structuredContent"]["connectionId"]
            common = {"connection_id": connection_id, "machine": "studio"}
            executed = rpc("tools/call", {"name": "concur_exec_command", "arguments": {**common, "cmd": "pwd"}})
            assert str(workdir) in json.dumps(executed)
            assert executed["structuredContent"]["exit_code"] == 0
            assert "session_id" not in executed["structuredContent"]
            assert "running" not in executed["structuredContent"]
            assert "exitCode" not in executed["structuredContent"]
            running = rpc("tools/call", {"name": "concur_exec_command", "arguments": {**common, "cmd": "sleep 0.5; printf relay-done", "login": False, "yield_time_ms": 250}})
            session_id = running["structuredContent"]["session_id"]
            assert "exit_code" not in running["structuredContent"]
            completed = rpc("tools/call", {"name": "concur_write_stdin", "arguments": {**common, "session_id": session_id, "yield_time_ms": 5000}})
            assert completed["structuredContent"]["exit_code"] == 0
            assert "session_id" not in completed["structuredContent"]
            assert completed["structuredContent"]["output"] == "relay-done"
            patch = "*** Begin Patch\n*** Add File: proof.txt\n+rust end-to-end proof\n*** End Patch\n"
            rpc("tools/call", {"name": "concur_apply_patch", "arguments": {**common, "patch": patch}})
            assert (workdir / "proof.txt").read_text() == "rust end-to-end proof\n"
            assert "studio" in json.dumps(rpc("tools/call", {"name": "concur_list_paired", "arguments": {"connection_ids": [connection_id]}}))
            rpc("tools/call", {"name": "concur_unpair", "arguments": {"connection_id": connection_id}})
            assert "studio" not in json.dumps(rpc("tools/call", {"name": "concur_list_paired", "arguments": {"connection_ids": [connection_id]}}))
            print("Rust Concur end-to-end test passed")
        finally:
            if agent is not None:
                agent.terminate()
                agent.wait(timeout=5)
            server.terminate()
            server.wait(timeout=5)


if __name__ == "__main__":
    main()

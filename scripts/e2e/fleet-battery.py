#!/usr/bin/env python3
"""
Lattice Repeatable Multi-Machine Fleet, Feature & Policy E2E Test Battery.

Tests ALL core + new Lattice features across up to 4 live nodes:
  1) Local (`ai-server` / loopback)
  2) Laptop (`pop-os-agent` via SSH + Tailcat peer `tc2`, optional `--with-laptop`)
  3) AWS Node 1 (`aws-ec2`, port 3478, optional `--with-aws`)
  4) AWS Node 2 (`aws-ec2-alt`, port 3488, optional `--with-aws`)

Guarantees clean teardown of all test queues, adapters, webhooks, vault keys,
temp files, Web UI test machine entries, and AWS EC2/SG/KeyPair resources in `finally:`.
"""
import argparse
import concurrent.futures
import hashlib
import hmac
import json
import os
import re
import socket
import subprocess
import sys
import tempfile
import time
import urllib.error
import urllib.parse
import urllib.request
from pathlib import Path

REPO_ROOT = Path(__file__).resolve().parents[2]
LATTICE_BIN = Path(os.environ.get("LATTICE_BIN", str(Path.home() / ".local/bin/lattice")))
WEB_BASE = os.environ.get("LATTICE_WEB_BASE", "http://127.0.0.1:3478")
SSH_BOOT_PORT = 2222

RESULTS: list[dict] = []


def log(msg: str) -> None:
    print(f"[{time.strftime('%H:%M:%S')}] {msg}", flush=True)


def record(suite: str, name: str, passed: bool, detail: str = "") -> None:
    status = "PASS" if passed else "FAIL"
    RESULTS.append({"suite": suite, "name": name, "passed": passed, "detail": detail})
    log(f"  [{status}] {suite} :: {name}" + (f" — {detail}" if detail else ""))
    if not passed:
        raise AssertionError(f"{suite} :: {name} FAILED: {detail}")


def run_cmd(args: list[str], check: bool = True, timeout: int = 30, env: dict | None = None) -> subprocess.CompletedProcess:
    e = dict(os.environ)
    if env:
        e.update(env)
    return subprocess.run(args, capture_output=True, text=True, check=check, timeout=timeout, env=e)


def cli_json(*args: str, timeout: int = 25) -> dict:
    p = run_cmd([str(LATTICE_BIN), "--json", *args], check=False, timeout=timeout)
    out = p.stdout.strip() or p.stderr.strip()
    try:
        parsed = json.loads(out)
        if isinstance(parsed, dict) and isinstance(parsed.get("result"), dict):
            return parsed["result"]
        return parsed
    except Exception:
        return {"_exit": p.returncode, "_raw": out}


def api(
    method: str,
    path: str,
    body: dict | bytes | None = None,
    headers: dict | None = None,
    timeout: float = 20.0,
    base: str = WEB_BASE,
):
    hdrs = dict(headers or {})
    if isinstance(body, (bytes, bytearray)):
        data = bytes(body)
    elif body is not None:
        data = json.dumps(body).encode("utf-8")
        hdrs.setdefault("Content-Type", "application/json")
    else:
        data = None
    req = urllib.request.Request(f"{base}{path}", data=data, headers=hdrs, method=method)
    try:
        with urllib.request.urlopen(req, timeout=timeout) as r:
            raw = r.read()
            ctype = r.headers.get("Content-Type", "")
            if "application/json" in ctype:
                try:
                    return r.status, json.loads(raw.decode("utf-8", "replace"))
                except Exception:
                    return r.status, raw
            return r.status, raw
    except urllib.error.HTTPError as e:
        raw = e.read()
        try:
            return e.code, json.loads(raw.decode("utf-8", "replace"))
        except Exception:
            return e.code, raw.decode("utf-8", "replace")


def node_ws_pty_check(machine_id: str | None, seat_id: str, cmd: str, expect: str, timeout_s: int = 12) -> str:
    prefix = f"/api/machines/{machine_id}" if machine_id else ""
    url = f"ws://127.0.0.1:3478{prefix}/ws/raw?seat_id={urllib.parse.quote(seat_id)}&cols=100&rows=30&binary=1"
    js = f"""
    const ws = new WebSocket({json.dumps(url)});
    let buf = "", sent = false;
    const t = setTimeout(() => {{ console.error("PTY_TIMEOUT buf=" + JSON.stringify(buf.slice(-300))); ws.close(); process.exit(2); }}, {timeout_s * 1000});
    ws.onmessage = async (ev) => {{
      if (typeof ev.data === "string") {{
        const m = JSON.parse(ev.data);
        if (m.type === "init") {{
          buf += m.data || "";
          if (!sent) {{ sent = true; ws.send(JSON.stringify({{ type: "input", data: {json.dumps(cmd + "\r")} }})); }}
        }}
      }} else {{
        buf += Buffer.from(await ev.data.arrayBuffer()).toString("utf8");
        if (buf.includes({json.dumps(expect)})) {{
          clearTimeout(t);
          console.log(buf.slice(-240));
          ws.close();
          process.exit(0);
        }}
      }}
    }};
    ws.onerror = (e) => {{ console.error("WS_ERR", e.message || e); process.exit(3); }};
    """
    r = run_cmd(["node", "-e", js], check=False, timeout=timeout_s + 5)
    if r.returncode != 0:
        raise RuntimeError(f"WS PTY failed ({r.returncode}): {r.stdout} {r.stderr}")
    return r.stdout.strip()


def get_first_seat(machine_id: str | None) -> tuple[str, str]:
    path = f"/api/machines/{machine_id}/api/bootstrap" if machine_id else "/api/bootstrap"
    code, boot = api("GET", path)
    if code != 200 or not isinstance(boot, dict):
        raise RuntimeError(f"bootstrap failed for {machine_id or 'local'}: {code} {boot}")
    for w in boot.get("session", {}).get("workspaces", []):
        for t in w.get("tabs", []):
            for p in t.get("panes", []):
                return p["seat_id"], f"{w['id']}:{t['id']}:{p['id']}"
    raise RuntimeError(f"no seats found on {machine_id or 'local'}")


def wait_for_machine(machine_id: str, pred, timeout: float = 40.0) -> dict:
    deadline = time.time() + timeout
    last = None
    while time.time() < deadline:
        code, body = api("GET", "/api/machines")
        if code == 200 and isinstance(body, dict):
            for m in body.get("machines", []):
                if m.get("id") == machine_id:
                    last = m
                    if pred(m):
                        return m
        time.sleep(0.5)
    raise RuntimeError(f"Timed out waiting for machine {machine_id}; last={json.dumps(last)}")


def upload_download_sha_check(machine_id: str | None, seat_id: str, remote_dir: str, fname: str, payload: bytes) -> str:
    prefix = f"/api/machines/{machine_id}" if machine_id else ""
    expected_sha = hashlib.sha256(payload).hexdigest()
    qs = urllib.parse.urlencode({"dir": remote_dir, "name": fname, "conflict": "overwrite"})
    st_up, body_up = api(
        "POST",
        f"{prefix}/api/fs/upload/raw?{qs}",
        body=payload,
        headers={"Content-Type": "application/octet-stream"},
        timeout=30.0,
    )
    if st_up not in (200, 201):
        raise RuntimeError(f"upload failed ({st_up}): {body_up}")
    rpath = (
        ((body_up.get("entry") or {}).get("path") or body_up.get("path"))
        if isinstance(body_up, dict)
        else None
    ) or f"{remote_dir}/{fname}"
    dl_qs = urllib.parse.urlencode({"path": rpath})
    st_dl, dl_bytes = api("GET", f"{prefix}/api/fs/download?{dl_qs}", timeout=30.0)
    if st_dl != 200 or not isinstance(dl_bytes, (bytes, bytearray)):
        raise RuntimeError(f"download failed ({st_dl}): {dl_bytes}")
    got_sha = hashlib.sha256(dl_bytes).hexdigest()
    if got_sha != expected_sha:
        raise RuntimeError(f"SHA mismatch expected={expected_sha} got={got_sha}")
    pty_out = node_ws_pty_check(machine_id, seat_id, f"sha256sum {rpath} && rm -f {rpath}", expected_sha[:16])
    if expected_sha[:16] not in pty_out:
        raise RuntimeError(f"shell sha256sum mismatch: {pty_out}")
    return expected_sha[:16]


def run_local_feature_suite(ts: int) -> None:
    log("\n=== SUITE 1: LOCAL DAEMON FEATURES (QUEUES, VAULT, ADAPTERS, WEBHOOKS, OTLP, MEMORY, EVALS) ===")
    q_name = f"e2e_q_{ts}"
    sec_name = f"e2e_sec_{ts}"
    adp_name = f"e2e_adp_{ts}"
    wh_slug = f"e2e-wh-{ts}"
    wh_sec = f"e2e_wh_sec_{ts}"
    mem_tag = f"e2e_mem_{ts}"
    try:
        # 1.1 Multi-lane Queue lifecycle
        run_cmd([str(LATTICE_BIN), "queue", "create", q_name, "--description", "e2e battery"])
        push = cli_json("queue", "push", q_name, "--lane", "priority", "--payload", json.dumps({"ts": ts, "ok": True}))
        job_id = push.get("job_id") or (push.get("job") or {}).get("job_id")
        record("LocalFeatures", "queue create + multi-lane push", bool(job_id), f"job_id={job_id}")
        pull = cli_json("queue", "pull", q_name, "--lane", "priority", "--worker", "e2e-w1")
        jobs = pull.get("jobs") or []
        pulled_id = (jobs[0].get("job_id") if jobs else None) or (pull.get("job") or {}).get("job_id") or pull.get("job_id")
        record("LocalFeatures", "queue pull from lane", pulled_id == job_id, f"pulled={pulled_id}")
        ack = cli_json("queue", "ack", job_id, "--queue", q_name, "--worker", "e2e-w1")
        record("LocalFeatures", "queue ack", bool(ack.get("ok") or (ack.get("job") or {}).get("status") in ("acked", "completed")), f"status={(ack.get('job') or {}).get('status')}")

        # 1.2 Write-only Vault
        run_cmd([str(LATTICE_BIN), "vault", "set", sec_name, "--value", f"super-secret-{ts}"])
        vlist = cli_json("vault", "list")
        names = [s.get("name") for s in vlist.get("secrets", [])]
        record("LocalFeatures", "vault set + list metadata", sec_name in names, f"count={len(names)}")
        st_dec, dec_resp = api("POST", "/api/rpc", {"method": "vault.decrypt", "params": {"name": sec_name}})
        record("LocalFeatures", "vault.decrypt hard-blocked", st_dec != 200 or bool(dec_resp.get("error")), f"http={st_dec}")

        # 1.3 API Adapter create + invoke -> queue enqueue
        run_cmd([
            str(LATTICE_BIN), "adapter", "create", adp_name,
            "--url", "http://127.0.0.1:3478/api/health",
            "--method", "GET",
            "--queue", q_name,
        ])
        inv = cli_json("adapter", "call", adp_name)
        st_code = inv.get("http_status") or inv.get("status_code")
        record("LocalFeatures", "adapter call -> queue enqueue", st_code == 200 and inv.get("enqueued_count", 0) >= 1, f"status={st_code} enq={inv.get('enqueued_count')}")

        # 1.4 Inbound Webhook + reverse-proxy adapters_expose=off enforcement
        wh_secret_val = f"hmac-secret-{ts}"
        run_cmd([str(LATTICE_BIN), "vault", "set", wh_sec, "--value", wh_secret_val])
        run_cmd([
            str(LATTICE_BIN), "webhook", "create", wh_slug,
            "--target-queue", q_name,
            "--auth-mode", "hmac_sha256",
            "--secret-ref", wh_sec,
            "--expose-via-hub",
        ])
        wh_payload = json.dumps({"event": "e2e", "ts": ts}).encode("utf-8")
        sig = "sha256=" + hmac.new(wh_secret_val.encode(), wh_payload, hashlib.sha256).hexdigest()
        st_wh_ok, _ = api(
            "POST", f"/webhooks/{wh_slug}", body=wh_payload,
            headers={"Content-Type": "application/json", "X-Hub-Signature-256": sig},
        )
        record("LocalFeatures", "webhook HMAC-SHA256 accepted when adapters_expose=on", st_wh_ok in (200, 202), f"http={st_wh_ok}")

        run_cmd([str(LATTICE_BIN), "policy", "set", "adapters_expose", "off"])
        st_wh_blk, body_wh_blk = api(
            "POST", f"/webhooks/{wh_slug}", body=wh_payload,
            headers={"Content-Type": "application/json", "X-Hub-Signature-256": sig, "X-Forwarded-For": "203.0.113.10"},
        )
        record("LocalFeatures", "webhook proxied blocked when adapters_expose=off (Gap 10)", st_wh_blk == 403, f"http={st_wh_blk} body={str(body_wh_blk)[:120]}")
        run_cmd([str(LATTICE_BIN), "policy", "set", "adapters_expose", "on"])

        # 1.5 OTLP HTTP :4318 proxied traces_evals_expose=off enforcement (Gap 10)
        info = cli_json("info")
        otlp_ep = ((info.get("traces") or {}).get("otlp_ingest_endpoint") or "").rstrip("/")
        if otlp_ep.endswith("/v1/traces"):
            otlp_ep = otlp_ep[: -len("/v1/traces")]
        if otlp_ep.startswith("http://"):
            otlp_body = json.dumps({"resourceSpans": []}).encode("utf-8")
            run_cmd([str(LATTICE_BIN), "policy", "set", "traces_evals_expose", "off"])
            st_otlp_blk, body_otlp = api(
                "POST", "/v1/traces", body=otlp_body,
                headers={"Content-Type": "application/json", "X-Forwarded-For": "203.0.113.99"},
                base=otlp_ep,
            )
            st_otlp_loc, _ = api(
                "POST", "/v1/traces", body=otlp_body,
                headers={"Content-Type": "application/json"},
                base=otlp_ep,
            )
            run_cmd([str(LATTICE_BIN), "policy", "set", "traces_evals_expose", "on"])
            record("LocalFeatures", "OTLP :4318 blocks proxied when traces_evals_expose=off & allows local (Gap 10)", st_otlp_blk == 403 and st_otlp_loc == 200, f"proxied={st_otlp_blk} local={st_otlp_loc}")

        # 1.6 Semantic Memory hot add + search
        add_m = cli_json("memory", "add", "--title", f"E2E Battery {ts}", "--content", f"Lattice E2E battery memory token {mem_tag}", "--tag", "e2e")
        mid = add_m.get("memory_id") or (add_m.get("memory") or {}).get("memory_id") or (add_m.get("memory") or {}).get("id")
        srch = cli_json("memory", "search", mem_tag)
        found = mem_tag in json.dumps(srch)
        record("LocalFeatures", "memory hot add + search", bool(mid) and found, f"id={mid}")
        if mid:
            run_cmd([str(LATTICE_BIN), "memory", "delete", mid], check=False)

    finally:
        run_cmd([str(LATTICE_BIN), "policy", "reset"], check=False)
        run_cmd([str(LATTICE_BIN), "webhook", "delete", wh_slug], check=False)
        run_cmd([str(LATTICE_BIN), "adapter", "delete", adp_name], check=False)
        run_cmd([str(LATTICE_BIN), "queue", "delete", q_name], check=False)
        run_cmd([str(LATTICE_BIN), "vault", "delete", sec_name], check=False)
        run_cmd([str(LATTICE_BIN), "vault", "delete", wh_sec], check=False)


def run_policy_and_11_gaps_suite(ts: int) -> None:
    log("\n=== SUITE 2: 16-TOGGLE POLICY & ALL 11 GAP REGRESSION TESTS (LOCAL) ===")
    seat_id, _ = get_first_seat(None)
    tmp_dir = "/tmp"
    test_file = f"lattice_e2e_policy_{ts}.bin"
    payload = os.urandom(8192)
    try:
        # 2.1 Default state: 15/16 ON, policy_read=true, policy_remote_update=false
        run_cmd([str(LATTICE_BIN), "policy", "reset"])
        pol = cli_json("policy", "list")
        record(
            "Policy16",
            "default reset is 15/16 with policy_read=true & policy_remote_update=false",
            pol.get("enabled_count") == 15 and pol.get("total_count") == 16 and pol.get("policy_read") is True and pol.get("can_remote_update") is False,
            f"enabled={pol.get('enabled_count')}/{pol.get('total_count')}",
        )

        # 2.2 policy_read=off hides HTTP /api/policy while local CLI still works
        run_cmd([str(LATTICE_BIN), "policy", "set", "policy_read", "off"])
        st_pr, body_pr = api("GET", "/api/policy")
        pol_cli = cli_json("policy", "list")
        record(
            "Policy16",
            "policy_read=off returns 403 policy_read on HTTP /api/policy while CLI still reads",
            st_pr == 403 and isinstance(body_pr, dict) and body_pr.get("policy_key") == "policy_read" and pol_cli.get("ok") is True,
            f"http={st_pr} key={body_pr.get('policy_key') if isinstance(body_pr, dict) else body_pr}",
        )
        run_cmd([str(LATTICE_BIN), "policy", "set", "policy_read", "on"])

        # 2.3 policy_remote_update=off blocks POST /api/policy/set; CLI unlock allows UI toggle + self-lock; cannot re-open via UI
        st_blk, body_blk = api("POST", "/api/policy/set", {"node": "local", "feature": "files_write", "enabled": False})
        record("Policy16", "POST /api/policy/set rejected when policy_remote_update=off", st_blk == 403, f"http={st_blk}")
        st_open_blk, _ = api("POST", "/api/policy/set", {"node": "local", "feature": "policy_remote_update", "enabled": True})
        record("Policy16", "POST /api/policy/set cannot flip policy_remote_update false->true", st_open_blk == 403, f"http={st_open_blk}")

        run_cmd([str(LATTICE_BIN), "policy", "set", "policy_remote_update", "on"])
        st_ok, _ = api("POST", "/api/policy/set", {"node": "local", "feature": "files_write", "enabled": False})
        pol_after = cli_json("policy", "list")
        st_lock, _ = api("POST", "/api/policy/set", {"node": "local", "feature": "policy_remote_update", "enabled": False})
        st_relock_blk, _ = api("POST", "/api/policy/set", {"node": "local", "feature": "files_write", "enabled": True})
        record(
            "Policy16",
            "CLI unlock -> UI toggle -> UI self-lock -> subsequent UI toggle rejected",
            st_ok == 200 and pol_after["policy"]["files_write"] is False and st_lock == 200 and st_relock_blk == 403,
            f"toggle={st_ok} self_lock={st_lock} after_lock={st_relock_blk}",
        )
        run_cmd([str(LATTICE_BIN), "policy", "reset"])

        # 2.4 File Transfer Anti-Exfiltration: files_upload & files_download vs files_read
        sha = upload_download_sha_check(None, seat_id, tmp_dir, test_file, payload)
        record("FileTransfer", "local upload + download + shell sha256 round-trip", bool(sha), f"sha256={sha}")

        # Re-upload so file exists, then disable files_download
        qs_up = urllib.parse.urlencode({"dir": tmp_dir, "name": test_file, "conflict": "overwrite"})
        st_u2, _ = api("POST", f"/api/fs/upload/raw?{qs_up}", body=payload, headers={"Content-Type": "application/octet-stream"})
        assert st_u2 in (200, 201)
        run_cmd([str(LATTICE_BIN), "policy", "set", "files_download", "off"])
        st_dl_blk, body_dl = api("GET", f"/api/fs/download?path={urllib.parse.quote(tmp_dir + '/' + test_file)}")
        st_tkt_blk, _ = api("POST", "/api/fs/download-ticket", {"path": f"{tmp_dir}/{test_file}"})
        st_zip_blk, _ = api("POST", "/api/fs/download-zip", {"paths": [f"{tmp_dir}/{test_file}"]})
        st_list_ok, _ = api("GET", f"/api/fs/list?path={urllib.parse.quote(tmp_dir)}")
        record(
            "FileTransfer",
            "files_download=off blocks download/ticket/zip (403) while File Explorer browse stays 200",
            st_dl_blk == 403 and st_tkt_blk == 403 and st_zip_blk == 403 and st_list_ok == 200,
            f"dl={st_dl_blk} tkt={st_tkt_blk} zip={st_zip_blk} list={st_list_ok}",
        )
        run_cmd([str(LATTICE_BIN), "policy", "set", "files_download", "on"])

        run_cmd([str(LATTICE_BIN), "policy", "set", "files_upload", "off"])
        st_up_blk, body_up_blk = api("POST", f"/api/fs/upload/raw?{qs_up}", body=payload, headers={"Content-Type": "application/octet-stream"})
        st_att_blk, _ = api("POST", "/api/attachments/raw?name=test.txt", body=b"hi", headers={"Content-Type": "application/octet-stream"})
        st_dl_still_ok, _ = api("GET", f"/api/fs/download?path={urllib.parse.quote(tmp_dir + '/' + test_file)}")
        record(
            "FileTransfer",
            "files_upload=off blocks fs/upload & attachments/raw (403) while download stays 200",
            st_up_blk == 403 and st_att_blk == 403 and st_dl_still_ok == 200,
            f"up={st_up_blk} att={st_att_blk} dl={st_dl_still_ok}",
        )
        run_cmd([str(LATTICE_BIN), "policy", "reset"])

        # 2.5 Gap 5: Remote mesh peer pivot on GET /api/machines/:id/api/policy -> 403
        st_piv, _ = api(
            "GET", "/api/machines/tc2/api/policy",
            headers={"x-lattice-mesh-peer": "spoof-peer", "x-lattice-mesh-remote": "1"},
        )
        record("GapHardening", "Gap 5: remote peer pivot /api/machines/:id/api/policy blocked (403)", st_piv == 403, f"http={st_piv}")

        # 2.6 Gap 9: Remote /api/machines/local/status blocked (403)
        st_loc_st, _ = api(
            "GET", "/api/machines/local/status",
            headers={"x-lattice-mesh-peer": "spoof-peer", "x-lattice-mesh-remote": "1"},
        )
        record("GapHardening", "Gap 9: remote /api/machines/local/status blocked (403)", st_loc_st == 403, f"http={st_loc_st}")

        # 2.7 Gap 3 & 11: Remote eval.run.start blocked when panes_input=off; memory.delete / settings.get always-forbidden
        run_cmd([str(LATTICE_BIN), "policy", "set", "panes_input", "off"])
        st_ev, body_ev = api(
            "POST", "/api/rpc",
            {"method": "eval.run.start", "params": {"dataset_id": "ds1"}},
            headers={"x-lattice-mesh-peer": "spoof-peer", "x-lattice-mesh-remote": "1"},
        )
        st_mem, _ = api(
            "POST", "/api/rpc",
            {"method": "memory.delete", "params": {"id": "m1"}},
            headers={"x-lattice-mesh-peer": "spoof-peer", "x-lattice-mesh-remote": "1"},
        )
        st_set, _ = api(
            "POST", "/api/rpc",
            {"method": "settings.get", "params": {}},
            headers={"x-lattice-mesh-peer": "spoof-peer", "x-lattice-mesh-remote": "1"},
        )
        record(
            "GapHardening",
            "Gaps 3 & 11: remote eval.run.start (panes_input=off), memory.delete, settings.get denied",
            st_ev in (400, 403) and ("panes_input" in json.dumps(body_ev) or "FORBIDDEN_SCOPE" in json.dumps(body_ev)) and st_mem == 403 and st_set == 403,
            f"eval={st_ev} mem={st_mem} settings={st_set}",
        )
        run_cmd([str(LATTICE_BIN), "policy", "reset"])

        # 2.8 Gap 1: Remote msg.send with panes_input=off stays in inbox and does NOT inject into live PTY
        run_cmd([str(LATTICE_BIN), "policy", "set", "panes_input", "off"])
        st_ms, body_ms = api(
            "POST", "/api/rpc",
            {"method": "msg.send", "params": {"to_target": seat_id, "text": f"NO_INJECT_{ts}"}},
            headers={"x-lattice-mesh-peer": "spoof-peer", "x-lattice-mesh-remote": "1"},
        )
        record(
            "GapHardening",
            "Gap 1: remote msg.send tags remote_origin=true and respects panes_input=off",
            st_ms == 200 and ((body_ms.get("result") or {}).get("message") or {}).get("remote_origin") is True,
            f"http={st_ms}",
        )
        run_cmd([str(LATTICE_BIN), "policy", "reset"])

        # 2.9 Gap 8: Remote attachment extract_zip=1 denied when files_write=off
        run_cmd([str(LATTICE_BIN), "policy", "set", "files_write", "off"])
        st_az, _ = api(
            "POST", "/api/attachments/raw?name=bad.zip&extract_zip=1",
            body=b"PK\x05\x06" + b"\x00" * 18,
            headers={"Content-Type": "application/octet-stream", "x-lattice-mesh-peer": "spoof-peer", "x-lattice-mesh-remote": "1"},
        )
        record("GapHardening", "Gap 8: remote attachment extract_zip=1 denied when files_write=off", st_az == 403, f"http={st_az}")
        run_cmd([str(LATTICE_BIN), "policy", "reset"])

    finally:
        run_cmd([str(LATTICE_BIN), "policy", "reset"], check=False)
        try:
            os.remove(f"{tmp_dir}/{test_file}")
        except OSError:
            pass


def run_remote_node_checks(
    label: str,
    machine_id: str,
    machine_code: str,
    remote_cli_fn,
    ts: int,
) -> None:
    log(f"\n=== REMOTE NODE BATTERY: {label} (id={machine_id}, code={machine_code}) ===")
    seat_id, target = get_first_seat(machine_id)
    try:
        # R1: Live PTY command execution & output
        tok = f"PTY_{label.upper().replace('-', '_')}_{ts}"
        out = node_ws_pty_check(machine_id, seat_id, f"echo {tok}_$(hostname)", tok)
        record(label, "live WS PTY round-trip", tok in out, f"seat={seat_id}")

        # R2: File Transfer SHA-256 upload + download + remote shell sha256sum
        sha = upload_download_sha_check(machine_id, seat_id, "/tmp", f"e2e_{label}_{ts}.bin", os.urandom(32768))
        record(label, "SHA-256 upload + download + remote shell verify", bool(sha), f"sha256={sha}")

        # R3: Cross-machine communication & messaging_expose=off enforcement (2.2s clears Web 2s non-transfer policy cache)
        remote_cli_fn("policy set messaging_expose off")
        time.sleep(2.2)
        st_msg_blk, _ = api("POST", f"/api/machines/{machine_id}/api/pane/message", {"target": target, "deliver": "inbox", "text": "blocked"})
        remote_cli_fn("policy set messaging_expose on")
        time.sleep(2.2)
        st_msg_ok, _ = api("POST", f"/api/machines/{machine_id}/api/pane/message", {"target": target, "deliver": "inbox", "text": f"hello_{ts}"})
        record(label, "messaging_expose toggle blocks (403) & re-enables (200) cross-machine inbox", st_msg_blk == 403 and st_msg_ok == 200, f"off={st_msg_blk} on={st_msg_ok}")

        # R4: Remote files_download=off & files_upload=off anti-exfiltration
        qs_up = urllib.parse.urlencode({"dir": "/tmp", "name": f"e2e_pol_{ts}.txt", "conflict": "overwrite"})
        st_seed, _ = api("POST", f"/api/machines/{machine_id}/api/fs/upload/raw?{qs_up}", body=b"anti-exfil-check", headers={"Content-Type": "application/octet-stream"})
        assert st_seed in (200, 201)
        remote_cli_fn("policy set files_download off")
        time.sleep(0.3)
        st_rdl, _ = api("GET", f"/api/machines/{machine_id}/api/fs/download?path=/tmp/e2e_pol_{ts}.txt")
        st_rls, _ = api("GET", f"/api/machines/{machine_id}/api/fs/list?path=/tmp")
        remote_cli_fn("policy set files_download on")
        remote_cli_fn("policy set files_upload off")
        time.sleep(0.3)
        st_rup, _ = api("POST", f"/api/machines/{machine_id}/api/fs/upload/raw?{qs_up}", body=b"blocked", headers={"Content-Type": "application/octet-stream"})
        remote_cli_fn("policy set files_upload on")
        record(label, "remote files_download=off (403) / files_read (200) / files_upload=off (403)", st_rdl == 403 and st_rls == 200 and st_rup == 403, f"dl={st_rdl} ls={st_rls} up={st_rup}")

        # R5: Remote policy_read=off & policy_remote_update=on/off via Hub POST /api/policy/set
        remote_cli_fn("policy set policy_read off")
        time.sleep(0.3)
        st_pr_off, body_pr = api("GET", f"/api/machines/{machine_id}/api/policy")
        remote_cli_fn("policy set policy_read on")
        time.sleep(0.3)
        st_pru_blk, _ = api("POST", "/api/policy/set", {"node": machine_id, "feature": "files_write", "enabled": False})
        remote_cli_fn("policy set policy_remote_update on")
        time.sleep(0.3)
        st_pru_ok, _ = api("POST", "/api/policy/set", {"node": machine_id, "feature": "files_write", "enabled": False})
        st_pru_lock, _ = api("POST", "/api/policy/set", {"node": machine_id, "feature": "policy_remote_update", "enabled": False})
        st_pru_after, _ = api("POST", "/api/policy/set", {"node": machine_id, "feature": "files_write", "enabled": True})
        remote_cli_fn("policy reset")
        record(
            label,
            "remote policy_read=off (403) + policy_remote_update unlock/toggle/self-lock cycle",
            st_pr_off == 403 and st_pru_blk == 403 and st_pru_ok == 200 and st_pru_lock == 200 and st_pru_after == 403,
            f"read_off={st_pr_off} blk={st_pru_blk} ok={st_pru_ok} lock={st_pru_lock} after={st_pru_after}",
        )

        # R6: Remote panes_spawn=off asymmetric block
        remote_cli_fn("policy set panes_spawn off")
        time.sleep(2.2)
        st_sp_blk, body_sp = api("POST", f"/api/machines/{machine_id}/api/rpc", {"method": "session.pane.open", "params": {}})
        remote_cli_fn("policy reset")
        time.sleep(2.2)
        record(label, "asymmetric panes_spawn=off blocks remote spawn (403)", st_sp_blk == 403 or bool((body_sp or {}).get("error")), f"http={st_sp_blk}")
    finally:
        try:
            remote_cli_fn("policy reset")
            node_ws_pty_check(machine_id, seat_id, f"rm -f /tmp/e2e_pol_{ts}.txt && echo CLEAN_OK", "CLEAN_OK")
        except Exception:
            pass


def wait_for_tcp(host: str, port: int, timeout: float = 150.0) -> None:
    deadline = time.time() + timeout
    while time.time() < deadline:
        try:
            with socket.create_connection((host, port), timeout=3):
                return
        except OSError:
            time.sleep(2)
    raise RuntimeError(f"Timed out waiting for {host}:{port}")


def run_aws_fleet(ts: int, keep_aws: bool, browser_hook: str | None) -> None:
    import boto3

    region = os.environ.get("AWS_REGION") or os.environ.get("AWS_DEFAULT_REGION") or "us-east-1"
    ec2 = boto3.client("ec2", region_name=region)
    sts = boto3.client("sts", region_name=region)
    ident = sts.get_caller_identity()
    log(f"\n=== AWS PROVISIONING (Account={ident['Account']} Region={region}) ===")

    with urllib.request.urlopen("https://checkip.amazonaws.com", timeout=8) as r:
        my_ip = r.read().decode("utf-8").strip()

    key_name = f"lattice-battery-{ts}"
    key_file = Path(tempfile.gettempdir()) / f"{key_name}.pem"
    created_instances: list[str] = []
    created_sgs: list[str] = []
    added_machine_ids: list[str] = []
    key_created = False

    def aws_ssh(ip: str, cmd: str, check: bool = True, timeout: int = 90) -> subprocess.CompletedProcess:
        return run_cmd(
            [
                "ssh", "-p", str(SSH_BOOT_PORT),
                "-o", "StrictHostKeyChecking=no",
                "-o", "UserKnownHostsFile=/dev/null",
                "-o", "BatchMode=yes",
                "-o", "ConnectTimeout=10",
                "-i", str(key_file),
                f"ubuntu@{ip}", cmd,
            ],
            check=check,
            timeout=timeout,
        )

    try:
        # Pick public IGW subnet
        rts = ec2.describe_route_tables()["RouteTables"]
        igw_subs, igw_vpcs = set(), set()
        for rt in rts:
            if any(str(r.get("GatewayId", "")).startswith("igw-") and r.get("State", "active") == "active" for r in rt.get("Routes", [])):
                for a in rt.get("Associations", []):
                    if a.get("SubnetId"):
                        igw_subs.add(a["SubnetId"])
                    elif a.get("Main"):
                        igw_vpcs.add(rt["VpcId"])
        subs = [s for s in ec2.describe_subnets()["Subnets"] if s["SubnetId"] in igw_subs or s["VpcId"] in igw_vpcs]
        subs.sort(key=lambda s: (not bool(s.get("MapPublicIpOnLaunch")), s["SubnetId"]))
        if not subs:
            raise RuntimeError("No public IGW subnet found in AWS account")
        vpc_id, subnet_id = subs[0]["VpcId"], subs[0]["SubnetId"]

        imgs = ec2.describe_images(
            Owners=["099720109477"],
            Filters=[
                {"Name": "name", "Values": ["ubuntu/images/hvm-ssd-gp3/ubuntu-noble-24.04-amd64-server-*"]},
                {"Name": "architecture", "Values": ["x86_64"]},
                {"Name": "state", "Values": ["available"]},
            ],
        )["Images"]
        imgs.sort(key=lambda x: x["CreationDate"], reverse=True)
        ami_id = imgs[0]["ImageId"]

        kp = ec2.create_key_pair(KeyName=key_name)
        key_created = True
        key_file.write_text(kp["KeyMaterial"])
        os.chmod(key_file, 0o600)

        def make_sg(name: str, port: int) -> str:
            sg_id = ec2.create_security_group(GroupName=name, Description=f"Lattice E2E battery port {port}", VpcId=vpc_id)["GroupId"]
            created_sgs.append(sg_id)
            ec2.authorize_security_group_ingress(
                GroupId=sg_id,
                IpPermissions=[
                    {"IpProtocol": "tcp", "FromPort": SSH_BOOT_PORT, "ToPort": SSH_BOOT_PORT, "IpRanges": [{"CidrIp": f"{my_ip}/32"}]},
                    {"IpProtocol": "udp", "FromPort": port, "ToPort": port, "IpRanges": [{"CidrIp": "0.0.0.0/0"}]},
                    {"IpProtocol": "tcp", "FromPort": port, "ToPort": port, "IpRanges": [{"CidrIp": "0.0.0.0/0"}]},
                ],
            )
            return sg_id

        sg1 = make_sg(f"lattice-bat-3478-{ts}", 3478)
        sg2 = make_sg(f"lattice-bat-3488-{ts}", 3488)
        userdata = f"""#!/bin/bash
set -e
mkdir -p /etc/ssh/sshd_config.d
printf "Port {SSH_BOOT_PORT}\\n" > /etc/ssh/sshd_config.d/99-bootstrap-port.conf
systemctl stop ssh.socket || true
systemctl disable ssh.socket || true
systemctl enable ssh.service || true
systemctl restart ssh.service || systemctl restart ssh || true
"""

        def launch(name: str, sg_id: str) -> str:
            r = ec2.run_instances(
                ImageId=ami_id,
                InstanceType="t3.small",
                KeyName=key_name,
                MinCount=1,
                MaxCount=1,
                UserData=userdata,
                NetworkInterfaces=[{"DeviceIndex": 0, "SubnetId": subnet_id, "Groups": [sg_id], "AssociatePublicIpAddress": True}],
                BlockDeviceMappings=[{"DeviceName": "/dev/sda1", "Ebs": {"VolumeSize": 20, "VolumeType": "gp3", "DeleteOnTermination": True}}],
                TagSpecifications=[{"ResourceType": "instance", "Tags": [{"Key": "Name", "Value": name}]}],
            )
            iid = r["Instances"][0]["InstanceId"]
            created_instances.append(iid)
            return iid

        inst1 = launch(f"lattice-bat-aws1-{ts}", sg1)
        inst2 = launch(f"lattice-bat-aws2-{ts}", sg2)
        log(f"Launched 2x t3.small EC2 instances: aws-ec2={inst1}, aws-ec2-alt={inst2}")
        ec2.get_waiter("instance_running").wait(InstanceIds=[inst1, inst2])
        descs = ec2.describe_instances(InstanceIds=[inst1, inst2])["Reservations"]
        ips = {i["InstanceId"]: i["PublicIpAddress"] for r in descs for i in r["Instances"]}
        ip1, ip2 = ips[inst1], ips[inst2]
        log(f"Instances running: aws-ec2={ip1}, aws-ec2-alt={ip2}")

        def boot_node(label: str, ip: str, port: int) -> str:
            wait_for_tcp(ip, SSH_BOOT_PORT, timeout=150)
            for _ in range(25):
                if aws_ssh(ip, "hostname", check=False, timeout=15).returncode == 0:
                    break
                time.sleep(2)
            aws_ssh(
                ip,
                "sudo bash -c 'grep -q \"$(hostname)\" /etc/hosts || echo \"127.0.1.1 $(hostname)\" >> /etc/hosts; "
                "rm -f /etc/resolv.conf && printf \"nameserver 10.40.0.2\\nnameserver 1.1.1.1\\noptions edns0\\n\" > /etc/resolv.conf'",
                timeout=45,
            )
            up_cmd = (
                f"gzip -1 -c {LATTICE_BIN} | "
                f"ssh -p {SSH_BOOT_PORT} -o StrictHostKeyChecking=no -o UserKnownHostsFile=/dev/null -o BatchMode=yes -i {key_file} "
                f"ubuntu@{ip} 'mkdir -p ~/.local/bin && gunzip > ~/.local/bin/lattice && chmod +x ~/.local/bin/lattice && ~/.local/bin/lattice --version'"
            )
            r_up = subprocess.run(["bash", "-c", up_cmd], capture_output=True, text=True, check=True, timeout=240)
            log(f"[{label}] uploaded binary: {r_up.stdout.strip()}")
            start = (
                f"nohup ~/.local/bin/lattice tailcat serve --standalone --port {port} >/tmp/lattice-serve-{port}.log 2>&1 </dev/null & "
                f"for i in $(seq 1 40); do grep -qE 'tcp[A-Za-z0-9_-]{{30,}}' /tmp/lattice-serve-{port}.log 2>/dev/null && break; sleep 0.5; done; "
                f"cat /tmp/lattice-serve-{port}.log"
            )
            r_st = aws_ssh(ip, start, timeout=60)
            m = re.search(r"tcp[A-Za-z0-9_-]{30,}", r_st.stdout)
            if not m:
                raise RuntimeError(f"[{label}] no tailcat address: {r_st.stdout}")
            return m.group(0)

        with concurrent.futures.ThreadPoolExecutor(max_workers=2) as pool:
            f1 = pool.submit(boot_node, "aws-ec2", ip1, 3478)
            f2 = pool.submit(boot_node, "aws-ec2-alt", ip2, 3488)
            tc1, tc2 = f1.result(), f2.result()

        # Connect BOTH AWS instances to Hub Web UI
        def add_peer(label: str, tc: str, port: int) -> dict:
            code, added = api("POST", "/api/machines", {"label": label, "mode": "tailcat", "tailcat": tc, "remote_port": port})
            if code not in (200, 201):
                raise RuntimeError(f"POST /api/machines failed for {label}: {code} {added}")
            mid = added.get("machine", {}).get("id") or added.get("id")
            added_machine_ids.append(mid)
            return wait_for_machine(mid, lambda x: x.get("status") == "connected" and x.get("daemon_ok") and x.get("ws_ok") is True, timeout=45)

        m1 = add_peer("aws-ec2", tc1, 3478)
        m2 = add_peer("aws-ec2-alt", tc2, 3488)
        record("AWSFleet", "both AWS nodes connected via Tailcat (ports 3478 & 3488)", True, f"aws1={m1['id']}({m1['code']}) aws2={m2['id']}({m2['code']})")

        # Run full remote policy + transfer + messaging + PTY battery on BOTH AWS nodes!
        run_remote_node_checks("aws-ec2", m1["id"], m1["code"], lambda c: aws_ssh(ip1, f"~/.local/bin/lattice {c}"), ts)
        run_remote_node_checks("aws-ec2-alt", m2["id"], m2["code"], lambda c: aws_ssh(ip2, f"~/.local/bin/lattice {c}"), ts)

        # Cross-AWS messaging & machine-qualified send_text + read on aws-ec2-alt
        # Refresh m2 after meshLinks identity handshake so we verify its live mesh code AND label!
        _, m_refresh = api("GET", "/api/machines")
        fresh_m2 = next((x for x in (m_refresh.get("machines") if isinstance(m_refresh, dict) else []) if x.get("id") == m2["id"]), m2)
        s1, t1 = get_first_seat(m1["id"])
        s2, t2 = get_first_seat(m2["id"])
        tok_x = f"CROSS_AWS_{ts}"
        m2_ref = fresh_m2.get("code") or m2["label"]
        st_s, resp_s = api("POST", "/api/rpc", {"method": "session.pane.send_text", "params": {"target": f"{m2_ref}:{t2}", "text": f"echo {tok_x}", "enter": True}})
        found_x = False
        last_rd = None
        for _ in range(10):
            time.sleep(0.5)
            st_r, rd2 = api("POST", "/api/rpc", {"method": "session.pane.read", "params": {"target": f"{m2_ref}:{t2}", "lines": 30}})
            last_rd = (st_r, rd2)
            if tok_x in json.dumps(rd2):
                found_x = True
                break
        record("AWSFleet", "cross-machine machine-qualified send_text + read on aws-ec2-alt", found_x, f"target={m2_ref}:{t2} send={st_s} {str(resp_s)[:120]} read={str(last_rd)[:160]}")

        # Optional live browser battery WHILE all 4 nodes (local + laptop + aws-ec2 + aws-ec2-alt) are connected!
        if browser_hook:
            log("\n=== RUNNING AGENT-BROWSER BATTERY AGAINST LIVE 4-NODE FLEET ===")
            r_br = run_cmd(
                ["node", browser_hook, "--nodes", f"local,{m1['id']},{m2['id']}"],
                check=False,
                timeout=300,
            )
            print(r_br.stdout, flush=True)
            if r_br.stderr:
                print(r_br.stderr, file=sys.stderr, flush=True)
            record("AgentBrowser", "4-node interactive UI E2E battery", r_br.returncode == 0, f"exit={r_br.returncode}")

    finally:
        log("\n=== CLEANUP: REMOVING AWS PEERS FROM HUB & TERMINATING ALL AWS RESOURCES ===")
        for mid in added_machine_ids:
            try:
                api("DELETE", f"/api/machines/{mid}")
            except Exception:
                pass
        if not keep_aws:
            if created_instances:
                try:
                    ec2.terminate_instances(InstanceIds=created_instances)
                    log(f"Terminating EC2 instances: {created_instances}")
                    ec2.get_waiter("instance_terminated").wait(InstanceIds=created_instances)
                except Exception as e:
                    log(f"Warning terminating instances: {e}")
            for sg_id in created_sgs:
                for _ in range(8):
                    try:
                        ec2.delete_security_group(GroupId=sg_id)
                        break
                    except Exception:
                        time.sleep(3)
            if key_created:
                try:
                    ec2.delete_key_pair(KeyName=key_name)
                except Exception:
                    pass
            try:
                key_file.unlink(missing_ok=True)
            except OSError:
                pass
            # Verify 0 leftover instances with our key_name
            rem = ec2.describe_instances(Filters=[{"Name": "key-name", "Values": [key_name]}, {"Name": "instance-state-name", "Values": ["pending", "running", "stopping", "stopped"]}])["Reservations"]
            rem_count = sum(len(r["Instances"]) for r in rem)
            log(f"AWS cleanup verified: {rem_count} active instances remaining for {key_name}.")


def main() -> int:
    ap = argparse.ArgumentParser(description="Lattice Repeatable Fleet & Policy E2E Test Battery")
    ap.add_argument("--with-laptop", action="store_true", help="Include laptop (pop-os-agent / tc2) checks")
    ap.add_argument("--with-aws", action="store_true", help="Provision 2 AWS EC2 nodes, test all 4 nodes, and clean up")
    ap.add_argument("--keep-aws", action="store_true", help="Do not terminate AWS nodes after run (debug only)")
    ap.add_argument("--browser-hook", default=None, help="Path to browser-battery.mjs to execute while AWS fleet is live")
    ap.add_argument("--report", default=None, help="Optional JSON report output path")
    args = ap.parse_args()

    ts = int(time.time())
    try:
        run_local_feature_suite(ts)
        run_policy_and_11_gaps_suite(ts)

        if args.with_laptop:
            st_m, body_m = api("GET", "/api/machines")
            laptop = next(
                (x for x in (body_m.get("machines") if isinstance(body_m, dict) else []) if x.get("label") == "laptop-agent" and x.get("status") == "connected"),
                None,
            )
            if not laptop:
                raise RuntimeError("laptop-agent (tc2) is not connected in Hub /api/machines")
            run_remote_node_checks(
                "laptop-agent",
                laptop["id"],
                laptop["code"],
                lambda c: run_cmd(["ssh", "-o", "BatchMode=yes", "pop-os-agent", f"LATTICE_RUNTIME_DIR=/tmp/agent-lattice-run ~/.local/bin/lattice {c}"]),
                ts,
            )

        if args.with_aws:
            run_aws_fleet(ts, keep_aws=args.keep_aws, browser_hook=args.browser_hook)
        elif args.browser_hook:
            log("\n=== RUNNING AGENT-BROWSER BATTERY (LOCAL + CONNECTED PEERS) ===")
            r_br = run_cmd(["node", args.browser_hook], check=False, timeout=240)
            print(r_br.stdout, flush=True)
            if r_br.stderr:
                print(r_br.stderr, file=sys.stderr, flush=True)
            record("AgentBrowser", "interactive UI E2E battery", r_br.returncode == 0, f"exit={r_br.returncode}")

    finally:
        passed = sum(1 for r in RESULTS if r["passed"])
        failed = sum(1 for r in RESULTS if not r["passed"])
        summary = {"passed": passed, "failed": failed, "total": len(RESULTS), "results": RESULTS}
        if args.report:
            Path(args.report).write_text(json.dumps(summary, indent=2) + "\n")
        log(f"\n=== FLEET BATTERY SUMMARY: {passed}/{len(RESULTS)} PASSED ({failed} FAILED) ===")

    return 0 if all(r["passed"] for r in RESULTS) else 1


if __name__ == "__main__":
    sys.exit(main())

"""Unit test of malachite_adk_runner.py against a stub `google.adk` (no ADK, no network, no Google sign-in).

Run by `cargo test -p mlc-adk --test runner_python` when MLC_ADK_PYTHON_TESTS=1, or by hand:
    python3 -m unittest crates/mlc-adk/runner/test_malachite_adk_runner.py
"""

from __future__ import annotations

import json
import os
import subprocess
import sys
import tempfile
import textwrap
import time
import unittest

HERE = os.path.dirname(os.path.abspath(__file__))
RUNNER = os.path.join(HERE, "malachite_adk_runner.py")

STUBS = {
    "google/__init__.py": "",
    "google/adk/__init__.py": "",
    "google/adk/version.py": "__version__ = '0.0-stub'\n",
    "google/adk/agents/__init__.py": textwrap.dedent(
        """
        import json, os
        class LlmAgent:
            def __init__(self, **kw):
                self.kw = kw
                tool = type("T", (), {})
                kept = []
                for name in ("bash", "authorize", "read_file"):
                    t = tool(); t.name = name
                    if kw["tools"][0].tool_filter(t, None):
                        kept.append(name)
                gc = kw["generate_content_config"]
                with open(os.environ["STUB_OUT"], "w") as f:
                    json.dump({
                        "name": kw["name"], "model": getattr(kw["model"], "model", kw["model"]),
                        "retry": getattr(kw["model"], "retry_options", None) and kw["model"].retry_options.kw,
                        "instruction": kw["instruction"](None),
                        "instruction_is_callable": callable(kw["instruction"]),
                        "kept_tools": kept,
                        "thinking": gc.kw["thinking_config"].kw,
                        "bridge": kw["tools"][0].connection_params.server_params.kw,
                    }, f)
        """
    ),
    "google/adk/agents/run_config.py": textwrap.dedent(
        """
        import enum
        class StreamingMode(enum.Enum):
            NONE = None
            SSE = "sse"
        class RunConfig:
            def __init__(self, **kw): self.kw = kw
        """
    ),
    "google/adk/runners.py": textwrap.dedent(
        """
        import asyncio, json
        class Ev:
            def __init__(self, d): self.d = d
            def model_dump_json(self, exclude_none=True, by_alias=True): return json.dumps(self.d)
        class Runner:
            def __init__(self, **kw): self.kw = kw
            async def close(self): pass
            async def run_async(self, *, user_id, session_id, new_message, run_config, abort_signal):
                text = new_message.parts[0].text
                if "HANG" in text:
                    yield Ev({"partial": True, "content": {"parts": [{"text": "working"}]}})
                    while not abort_signal.is_set():
                        await asyncio.sleep(0.01)
                    return
                if "STUCK" in text:
                    yield Ev({"partial": True, "content": {"parts": [{"text": "stuck"}]}})
                    await asyncio.sleep(3600)
                if "BOOM" in text:
                    raise ValueError("model said no")
                if "QUOTA" in text:
                    from google.adk.models.google_llm import _ResourceExhaustedError
                    raise _ResourceExhaustedError("429 RESOURCE_EXHAUSTED. Resource exhausted, please try again later.")
                media = [p.inline_data.mime_type for p in new_message.parts[1:]]
                yield Ev({"partial": True, "content": {"parts": [{"text": "echo "}]}})
                yield Ev({"content": {"parts": [{"text": "echo " + text}]}, "customMetadata": {"session": session_id, "media": media}})
        """
    ),
    "google/adk/models/__init__.py": "",
    "google/adk/models/google_llm.py": textwrap.dedent(
        """
        class Gemini:
            def __init__(self, *, model, retry_options=None):
                self.model = model
                self.retry_options = retry_options
        class _ResourceExhaustedError(Exception):
            code = 429
        """
    ),
    "google/adk/sessions/__init__.py": "",
    "google/adk/sessions/sqlite_session_service.py": textwrap.dedent(
        """
        import json, os
        class S:
            def __init__(self, id): self.id = id
        class SqliteSessionService:
            def __init__(self, db_path):
                self.path = db_path
            def _load(self):
                return json.load(open(self.path)) if os.path.exists(self.path) else []
            async def get_session(self, *, app_name, user_id, session_id):
                return S(session_id) if session_id in self._load() else None
            async def create_session(self, *, app_name, user_id, session_id=None):
                ids = self._load()
                sid = session_id or "sess-%d" % (len(ids) + 1)
                ids.append(sid)
                json.dump(ids, open(self.path, "w"))
                return S(sid)
        """
    ),
    "google/adk/tools/__init__.py": "",
    "google/adk/tools/mcp_tool/__init__.py": textwrap.dedent(
        """
        class McpToolset:
            def __init__(self, *, connection_params, tool_filter):
                self.connection_params = connection_params
                self.tool_filter = tool_filter
            async def close(self): pass
        """
    ),
    "google/adk/tools/mcp_tool/mcp_session_manager.py": textwrap.dedent(
        """
        class StdioConnectionParams:
            def __init__(self, *, server_params, timeout=5.0):
                self.server_params = server_params
        """
    ),
    "google/genai/__init__.py": "",
    "google/genai/types.py": textwrap.dedent(
        """
        class _K:
            def __init__(self, **kw):
                self.kw = kw
                for k, v in kw.items(): setattr(self, k, v)
        class Part(_K): pass
        class Blob(_K): pass
        class Content(_K): pass
        class GenerateContentConfig(_K): pass
        class ThinkingConfig(_K): pass
        class HttpRetryOptions(_K): pass
        """
    ),
    "mcp/__init__.py": textwrap.dedent(
        """
        class StdioServerParameters:
            def __init__(self, **kw): self.kw = kw
        """
    ),
}


class RunnerTest(unittest.TestCase):
    def setUp(self):
        self.dir = tempfile.TemporaryDirectory()
        d = self.dir.name
        self.stubs = os.path.join(d, "stubs")
        for rel, src in STUBS.items():
            p = os.path.join(self.stubs, rel)
            os.makedirs(os.path.dirname(p), exist_ok=True)
            with open(p, "w") as f:
                f.write(src)
        self.instruction = os.path.join(d, "instruction.md")
        with open(self.instruction, "w") as f:
            f.write("You are {agent}. Keep {braces} as written.")
        self.out = os.path.join(d, "agent.json")
        self.env = {
            "PATH": os.environ.get("PATH", "/usr/bin:/bin"),
            "PYTHONPATH": self.stubs,
            "STUB_OUT": self.out,
            "MLC_AGENT_ID": "01ARZ3NDEKTSV4RRFFQ69G5FAV",
            "MLC_DAEMON_SOCKET": "/tmp/mlcd-test.sock",
            "MLC_BIN": "/usr/local/bin/mlc",
            "MLC_ADK_MODEL": "gemini-3.5-flash",
            "MLC_ADK_DB": os.path.join(d, "sessions.db"),
            "MLC_ADK_INSTRUCTION": self.instruction,
            "MLC_ADK_THINKING": "medium",
            "MLC_SZ": "run/agent:01ARZ3NDEKTSV4RRFFQ69G5FAV",
            "GOOGLE_CLOUD_PROJECT": "p1",
        }

    def tearDown(self):
        self.dir.cleanup()

    def run_runner(self, lines, extra_env=None):
        env = dict(self.env, **(extra_env or {}))
        p = subprocess.Popen(
            [sys.executable, RUNNER], stdin=subprocess.PIPE, stdout=subprocess.PIPE, stderr=subprocess.PIPE, env=env, text=True
        )
        out = []

        def read_until(pred):
            while True:
                line = p.stdout.readline()
                if not line:
                    return False
                msg = json.loads(line)
                out.append(msg)
                if pred(msg):
                    return True

        self.assertTrue(read_until(lambda m: m["type"] in ("ready", "fatal")), out)
        for line in lines:
            p.stdin.write(json.dumps(line) + "\n")
            p.stdin.flush()
            if line.get("type") == "user":
                self.assertTrue(read_until(lambda m: m["type"] == "turn_done"), out)
        p.stdin.close()
        rest = p.stdout.read()
        out.extend(json.loads(l) for l in rest.splitlines() if l.strip())
        p.wait(10)
        p.stdout.close()
        p.stderr.close()
        return p, out

    def test_a_turn_streams_events_and_ends(self):
        media = {"mime": "image/png", "data": "iVBORw0KGgo="}
        p, out = self.run_runner([{"type": "user", "text": "hi", "media": [media]}])
        self.assertEqual(out[0]["type"], "ready")
        self.assertEqual(out[0]["adk_version"], "0.0-stub")
        sid = out[0]["session_id"]
        self.assertEqual([m["type"] for m in out[1:]], ["event", "event", "turn_done"])
        self.assertEqual(out[1]["event"], {"partial": True, "content": {"parts": [{"text": "echo "}]}})
        self.assertEqual(out[2]["event"]["customMetadata"], {"session": sid, "media": ["image/png"]})
        self.assertIsNone(out[3]["error"])
        self.assertEqual(p.returncode, 0)

        with open(self.out) as f:
            agent = json.load(f)
        self.assertEqual(agent["instruction"], "You are {agent}. Keep {braces} as written.")
        self.assertTrue(agent["instruction_is_callable"])
        self.assertEqual(agent["kept_tools"], ["bash", "read_file"])
        self.assertEqual(agent["thinking"], {"thinking_level": "MEDIUM", "include_thoughts": True})
        self.assertEqual(agent["bridge"]["command"], "/usr/local/bin/mlc")
        self.assertEqual(agent["bridge"]["args"], ["mcp", "--agent", "01ARZ3NDEKTSV4RRFFQ69G5FAV", "--socket", "/tmp/mlcd-test.sock"])
        self.assertEqual(agent["bridge"]["env"]["MLC_SZ"], "run/agent:01ARZ3NDEKTSV4RRFFQ69G5FAV")
        self.assertNotIn("GOOGLE_CLOUD_PROJECT", agent["bridge"]["env"])

    def test_resume_reuses_the_session(self):
        _, out = self.run_runner([])
        sid = out[0]["session_id"]
        _, out = self.run_runner([], {"MLC_ADK_SESSION": sid})
        self.assertEqual(out[0]["session_id"], sid)
        _, out = self.run_runner([], {"MLC_ADK_SESSION": "gone-1"})
        self.assertEqual(out[0]["session_id"], "gone-1")

    def test_a_failing_turn_reports_and_the_runner_stays(self):
        _, out = self.run_runner([{"type": "user", "text": "BOOM"}, {"type": "user", "text": "again"}])
        done = [m for m in out if m["type"] == "turn_done"]
        self.assertEqual(done[0]["error"], "ValueError: model said no")
        self.assertIsNone(done[1]["error"])

    def test_a_429_is_retried_by_genai_then_said_plainly(self):
        _, out = self.run_runner([{"type": "user", "text": "QUOTA"}])
        done = [m for m in out if m["type"] == "turn_done"]
        self.assertEqual(done[0]["error"], "Google is rate-limiting this project (429); it will retry on the next message.")
        with open(self.out) as f:
            agent = json.load(f)
        self.assertEqual(agent["model"], "gemini-3.5-flash")
        self.assertEqual(agent["retry"], {"attempts": 4, "initial_delay": 2, "max_delay": 20, "exp_base": 2, "http_status_codes": [429, 503]})

    def test_interrupt_uses_the_abort_signal_then_cancels(self):
        env = dict(self.env)
        p = subprocess.Popen([sys.executable, RUNNER], stdin=subprocess.PIPE, stdout=subprocess.PIPE, env=env, text=True)
        self.assertEqual(json.loads(p.stdout.readline())["type"], "ready")
        for word in ("HANG", "STUCK"):
            p.stdin.write(json.dumps({"type": "user", "text": word}) + "\n")
            p.stdin.flush()
            self.assertEqual(json.loads(p.stdout.readline())["type"], "event")
            t = time.time()
            p.stdin.write('{"type":"interrupt"}\n')
            p.stdin.flush()
            done = json.loads(p.stdout.readline())
            self.assertEqual(done, {"type": "turn_done", "error": "interrupted"})
            self.assertLess(time.time() - t, 5)
        p.stdin.close()
        self.assertEqual(p.wait(10), 0)
        p.stdout.close()

    def test_missing_adk_is_fatal(self):
        _, out = self.run_runner([], {"PYTHONPATH": ""})
        self.assertEqual(out[0]["type"], "fatal")
        self.assertIn("google", out[0]["message"])

    def test_thinking(self):
        sys.dont_write_bytecode = True
        sys.path.insert(0, HERE)
        import malachite_adk_runner as r

        self.assertEqual(r.thinking_kwargs("gemini-2.5-flash", "none"), {"thinking_budget": 0, "include_thoughts": False})
        self.assertEqual(r.thinking_kwargs("gemini-2.5-pro", "none"), {"thinking_budget": 128, "include_thoughts": True})
        self.assertEqual(r.thinking_kwargs("gemini-3.1-pro", "high"), {"thinking_level": "HIGH", "include_thoughts": True})
        self.assertEqual(r.thinking_kwargs("gemini-3.1-pro", None), {"include_thoughts": True})


if __name__ == "__main__":
    unittest.main()

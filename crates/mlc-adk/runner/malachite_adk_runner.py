"""Malachite's ADK runner (docs/specs/gemini.md Part 2, section 8).

One Malachite agent as one ADK LlmAgent, driven through google.adk.runners.Runner and spoken to over stdio:

  in  (stdin, one JSON object per line):  {"type":"user","text":...,"media":[{"mime":...,"data":<base64>}]}
                                           {"type":"interrupt"}
  out (stdout, one JSON object per line): {"type":"ready","session_id":...,"adk_version":...}
                                           {"type":"event","event":<an ADK Event as /run_sse sends it>}
                                           {"type":"turn_done","error":null|"..."}
                                           {"type":"fatal","message":"..."}

stderr is ADK's log. Closing stdin ends the process. Written by mlcd to <data>/adk/runner/ and run as
`<venv>/bin/python -I malachite_adk_runner.py`; do not edit the copy there, it is replaced.

The agent has exactly one toolset: Malachite's tools through the `mlc mcp` bridge (every call is decided by
Malachite's policy inside mlcd). No ADK built-in tools, no code executor, no sub-agents (G12). The instruction is a
callable so ADK does not fill `{key}` placeholders in Malachite's prompt (G18).

Environment: MLC_AGENT_ID, MLC_DAEMON_SOCKET, MLC_BIN, MLC_ADK_MODEL, MLC_ADK_DB, MLC_ADK_INSTRUCTION, optional
MLC_ADK_SESSION (resume) and MLC_ADK_THINKING (none|minimal|low|medium|high); GOOGLE_CLOUD_PROJECT,
GOOGLE_CLOUD_LOCATION, GOOGLE_GENAI_USE_ENTERPRISE / GOOGLE_GENAI_USE_VERTEXAI, GOOGLE_APPLICATION_CREDENTIALS.
Checked against google-adk 2.11.0.
"""

from __future__ import annotations

import asyncio
import base64
import json
import os
import signal
import sys
import threading

APP_NAME = "malachite"
USER_ID = "malachite"
AGENT_NAME = "malachite"
# Tools the model must not see: `authorize` is Claude Code's permission prompt tool (G17).
HIDDEN_TOOLS = frozenset({"authorize"})
# Seconds an interrupted turn gets to stop on its own (ADK's abort signal) before its task is cancelled.
ABORT_GRACE = 2.0

_proto = None
_proto_lock = threading.Lock()


def _claim_stdout():
    """Keep fd 1 for the protocol; anything else that writes to stdout (prints, C libraries) goes to stderr."""
    global _proto
    fd = os.dup(1)
    os.dup2(2, 1)
    _proto = os.fdopen(fd, "w", encoding="utf-8", buffering=1)
    sys.stdout = sys.stderr


def emit_raw(line):
    with _proto_lock:
        _proto.write(line + "\n")
        _proto.flush()


def emit(obj):
    emit_raw(json.dumps(obj, ensure_ascii=False, separators=(",", ":")))


def log(msg):
    print("malachite_adk_runner: " + msg, file=sys.stderr, flush=True)


LEVELS = {"none": "MINIMAL", "minimal": "MINIMAL", "low": "LOW", "medium": "MEDIUM", "high": "HIGH"}
BUDGETS = {"none": 0, "minimal": 512, "low": 1024, "medium": 8192, "high": 24576}


def thinking_kwargs(model, effort):
    """ThinkingConfig arguments: thinking_level for Gemini 3 and newer, thinking_budget for 2.x."""
    effort = (effort or "").strip().lower()
    if effort not in LEVELS:
        return {"include_thoughts": True}
    if model.startswith("gemini-2"):
        budget = BUDGETS[effort]
        if budget == 0 and "pro" in model:
            budget = 128  # 2.5 Pro cannot switch thinking off
        return {"thinking_budget": budget, "include_thoughts": budget != 0}
    return {"thinking_level": LEVELS[effort], "include_thoughts": True}


# Google's 429s and 503s are retried by google-genai before a turn fails (like the direct Vertex route, G9):
# 8 attempts, 4 s doubling to at most 60 s (about 4 minutes): a new project's shared Vertex quota throws bursts of 429s.
RETRY = {"attempts": 8, "initial_delay": 4, "max_delay": 60, "exp_base": 2, "http_status_codes": [429, 503]}

RATE_LIMITED = "Google is rate-limiting this project (429); it will retry on the next message."


def gemini_model(types, model):
    """The Gemini model with retries on 429/503; the bare model name when this ADK has no `Gemini.retry_options`."""
    try:
        from google.adk.models.google_llm import Gemini

        return Gemini(model=model, retry_options=types.HttpRetryOptions(**RETRY))
    except Exception as e:
        log("no retry options for the model (%s); Google's 429s end the turn" % type(e).__name__)
        return model


def turn_error(e):
    """One sentence for a failed turn: a 429 in plain words, anything else as `Type: message`."""
    code = getattr(e, "code", None)
    text = str(e)
    if code == 429 or "RESOURCE_EXHAUSTED" in text or type(e).__name__ in ("_ResourceExhaustedError", "ResourceExhausted"):
        return RATE_LIMITED
    return "%s: %s" % (type(e).__name__, text)


def keep_tool(tool, readonly_context=None):
    return getattr(tool, "name", "") not in HIDDEN_TOOLS


def bridge_env():
    """The `mlc mcp` bridge's environment: ours (already an allow-list) without the Google variables."""
    return {k: v for k, v in os.environ.items() if not k.startswith("GOOGLE_")}


def user_content(types, msg):
    parts = []
    text = msg.get("text") or ""
    if text:
        parts.append(types.Part(text=text))
    for m in msg.get("media") or []:
        try:
            data = base64.b64decode(m.get("data") or "")
        except Exception:
            log("a media item was not base64; skipped")
            continue
        parts.append(types.Part(inline_data=types.Blob(mime_type=m.get("mime") or "application/octet-stream", data=data)))
    if not parts:
        parts.append(types.Part(text=""))
    return types.Content(role="user", parts=parts)


def event_line(event, public_event):
    ev = public_event(event)
    return '{"type":"event","event":' + ev.model_dump_json(exclude_none=True, by_alias=True) + "}"


def adk_version():
    try:
        from google.adk import version

        return getattr(version, "__version__", None)
    except Exception:
        return None


def build(env):
    """The agent, its toolset, the session service, the runner and the helpers. Raises when ADK is missing."""
    from google.adk.agents import LlmAgent
    from google.adk.agents.run_config import RunConfig, StreamingMode
    from google.adk.runners import Runner
    from google.adk.sessions.sqlite_session_service import SqliteSessionService
    from google.adk.tools.mcp_tool import McpToolset
    from google.adk.tools.mcp_tool.mcp_session_manager import StdioConnectionParams
    from google.genai import types
    from mcp import StdioServerParameters

    try:
        from google.adk.events._internal_metadata import public_event
    except Exception:
        def public_event(e):
            return e

    with open(env["MLC_ADK_INSTRUCTION"], encoding="utf-8") as f:
        instruction_text = f.read()

    def instruction(ctx):
        return instruction_text

    model = env["MLC_ADK_MODEL"]
    toolset = McpToolset(
        connection_params=StdioConnectionParams(
            server_params=StdioServerParameters(
                command=env["MLC_BIN"],
                args=["mcp", "--agent", env["MLC_AGENT_ID"], "--socket", env["MLC_DAEMON_SOCKET"]],
                env=bridge_env(),
                cwd=os.getcwd(),
            ),
            timeout=30.0,
        ),
        tool_filter=keep_tool,
    )
    agent = LlmAgent(
        name=AGENT_NAME,
        model=gemini_model(types, model),
        instruction=instruction,
        tools=[toolset],
        generate_content_config=types.GenerateContentConfig(
            thinking_config=types.ThinkingConfig(**thinking_kwargs(model, env.get("MLC_ADK_THINKING")))
        ),
    )
    sessions = SqliteSessionService(env["MLC_ADK_DB"])
    runner = Runner(app_name=APP_NAME, agent=agent, session_service=sessions)
    run_config = RunConfig(streaming_mode=StreamingMode.SSE)
    return runner, toolset, sessions, run_config, types, public_event


async def open_session(sessions, wanted):
    if wanted:
        s = await sessions.get_session(app_name=APP_NAME, user_id=USER_ID, session_id=wanted)
        if s is not None:
            return s
        log("the session to resume was not found; starting it again under the same id")
    return await sessions.create_session(app_name=APP_NAME, user_id=USER_ID, session_id=wanted or None)


def start_stdin_reader(loop, queue):
    def read():
        for raw in sys.stdin.buffer:
            line = raw.strip()
            if not line:
                continue
            try:
                msg = json.loads(line)
            except Exception:
                log("a stdin line was not JSON; ignored")
                continue
            loop.call_soon_threadsafe(queue.put_nowait, msg)
        loop.call_soon_threadsafe(queue.put_nowait, None)

    threading.Thread(target=read, name="stdin", daemon=True).start()


class Turns:
    def __init__(self, runner, session_id, run_config, types, public_event):
        self.runner = runner
        self.session_id = session_id
        self.run_config = run_config
        self.types = types
        self.public_event = public_event
        self.task = None
        self.abort = None

    def busy(self):
        return self.task is not None and not self.task.done()

    def start(self, msg):
        if self.busy():
            emit({"type": "turn_done", "error": "a turn is already running"})
            return
        self.abort = asyncio.Event()
        self.task = asyncio.ensure_future(self.run(user_content(self.types, msg), self.abort))

    async def run(self, content, abort):
        error = None
        try:
            async for event in self.runner.run_async(
                user_id=USER_ID,
                session_id=self.session_id,
                new_message=content,
                run_config=self.run_config,
                abort_signal=abort,
            ):
                emit_raw(event_line(event, self.public_event))
            if abort.is_set():
                error = "interrupted"
        except asyncio.CancelledError:
            error = "interrupted"
        except Exception as e:  # the turn fails, the runner stays
            error = turn_error(e)
            log("turn failed: " + error)
        emit({"type": "turn_done", "error": error})

    def interrupt(self):
        if not self.busy():
            return
        self.abort.set()
        task = self.task
        asyncio.get_running_loop().call_later(ABORT_GRACE, lambda: task.done() or task.cancel())

    def cancel_now(self):
        if self.busy():
            self.abort.set()
            self.task.cancel()

    async def finish(self):
        if self.task is not None:
            try:
                await self.task
            except BaseException:
                pass


async def amain():
    env = os.environ
    try:
        runner, toolset, sessions, run_config, types, public_event = build(env)
        session = await open_session(sessions, env.get("MLC_ADK_SESSION") or None)
    except Exception as e:
        emit({"type": "fatal", "message": "%s: %s" % (type(e).__name__, e)})
        return 2

    turns = Turns(runner, session.id, run_config, types, public_event)
    loop = asyncio.get_running_loop()
    try:
        loop.add_signal_handler(signal.SIGINT, turns.cancel_now)
    except (NotImplementedError, RuntimeError):
        pass
    queue = asyncio.Queue()
    start_stdin_reader(loop, queue)
    emit({"type": "ready", "session_id": session.id, "adk_version": adk_version()})

    while True:
        msg = await queue.get()
        if msg is None:
            break
        kind = msg.get("type")
        if kind == "user":
            turns.start(msg)
        elif kind == "interrupt":
            turns.interrupt()
        else:
            log("unknown stdin line type %r; ignored" % (kind,))

    turns.cancel_now()
    await turns.finish()
    for closer in (getattr(runner, "close", None), getattr(toolset, "close", None)):
        if closer is not None:
            try:
                await asyncio.wait_for(closer(), 5)
            except BaseException:
                pass
    return 0


def main():
    _claim_stdout()
    try:
        code = asyncio.run(amain())
    except KeyboardInterrupt:
        code = 130
    except BaseException as e:
        emit({"type": "fatal", "message": "%s: %s" % (type(e).__name__, e)})
        code = 1
    sys.exit(code)


if __name__ == "__main__":
    main()

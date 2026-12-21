#!/usr/bin/env python3
"""Local stand-in for OpenAI's GPT-Live primary WebSocket and the Decisions endpoint.

Written from OpenAI's official docs (listed in docs/openai/README.md), independently of the Rust client,
so that an end-to-end run checks the client against the documented protocol
rather than against its own assumptions. Standard library only, no network
beyond 127.0.0.1.

    python3 tools/mock_openai.py [--request "spoken user request"] [--calls JSON]
                                 [--predicate 0.91] [--port 0]

The session must use Responses delegation. The mock plays the delegated model:
after the spoken request it asks for function calls (from `--calls`, a JSON
list of rounds, each a list of `{"name", "arguments"}`; without it a round is
chosen from the request and the instructions by `plan()`), waits for every `function_call_output`
and the `response.create` that continues the backend, and then speaks the tool
results back as the assistant.

Prints `PORT <n>` once listening. Serves one Live session, prints a JSON report
on stdout when that session ends, and exits 0 when the client followed the
protocol (non-zero with `problems` otherwise).
"""

import argparse
import asyncio
import base64
import hashlib
import json
import math
import re
import struct
import sys

MOCK_KEY = "mock-key-not-a-secret"
WS_GUID = "258EAFA5-E914-47DA-95CA-C5AB0DC85B11"
DELEGATION_ID = "del_mock_1"
VALID_SERVICE_TIERS = {
    "auto",
    "default",
    "fast_tier_temp_pilot",
    "flex",
    "priority",
    "ultrafast",
}

report = {
    "session_start_ok": False,
    "service_tier": None,
    "audio_append_events": 0,
    "audio_bytes": 0,
    "commentary": [],
    "thinking": [],
    "initial_thinking_count": 0,
    "tools_offered": 0,
    "function_calls": [],
    "function_outputs": [],
    "response_creates": 0,
    "decisions_requests": 0,
    "decisions_questions": [],
    "responses_requests": 0,
    "responses_models": [],
    "responses_with_memory": 0,
    "close_requested": False,
    "problems": [],
}
done = None
predicate_probability = 0.91


def problem(text):
    report["problems"].append(text)


def check_key(headers, where):
    if headers.get("authorization") != f"Bearer {MOCK_KEY}":
        # Never echo what was sent: it could be a real key.
        problem(f"{where}: Authorization was not the mock key")


async def read_head(reader):
    raw = await reader.readuntil(b"\r\n\r\n")
    lines = raw.decode("latin-1").split("\r\n")
    method, path, _ = lines[0].split(" ", 2)
    headers = {}
    for line in lines[1:]:
        if ":" in line:
            name, value = line.split(":", 1)
            headers[name.strip().lower()] = value.strip()
    return method, path, headers


# ------------------------------------------------------------------ decisions


def decide(question, evidence):
    kind, name = question.get("type"), question.get("name")
    if kind == "predicate":
        return {"type": "predicate", "name": name, "probability": predicate_probability}
    if kind != "choice":
        problem(f"decisions: unsupported question type {kind!r}")
        return {"type": kind, "name": name}
    values = [choice.get("value") for choice in question.get("choices", [])]
    picked = values[0] if values else None
    rest = max(len(values) - 1, 1)
    return {
        "type": "choice",
        "name": name,
        "choice": picked,
        "probabilities": [
            {"value": value, "probability": 0.9 if value == picked else round(0.1 / rest, 4)}
            for value in values
        ],
        "confidence": 0.9,
    }


async def serve_decisions(reader, writer, headers):
    check_key(headers, "decisions")
    body = json.loads(await reader.readexactly(int(headers.get("content-length", "0"))))
    report["decisions_requests"] += 1
    if body.get("model") != "gpt-6-luna":
        problem(f"decisions: model was {body.get('model')!r}")
    evidence = body.get("input")
    if not isinstance(evidence, str):
        evidence = json.dumps(evidence, ensure_ascii=False)
    questions = body.get("questions") or []
    if not 1 <= len(questions) <= 400:
        problem(f"decisions: {len(questions)} questions")
    report["decisions_questions"].append([q.get("name") for q in questions])
    payload = json.dumps(
        {
            "id": f"dec_mock_{report['decisions_requests']}",
            "object": "decision",
            "model": "gpt-6-luna",
            "answers": [decide(question, evidence) for question in questions],
            "usage": {"input_tokens": 120, "output_tokens": 0, "total_tokens": 120},
        }
    ).encode()
    writer.write(
        b"HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nConnection: close\r\n"
        + f"Content-Length: {len(payload)}\r\n\r\n".encode()
        + payload
    )
    await writer.drain()
    writer.close()


# ------------------------------------------------------------------ responses


def mock_card_for(prompt):
    title = "Thread"
    project = ""
    for line in prompt.splitlines():
        if line.startswith("Titel:"):
            title = line.split(":", 1)[1].strip() or title
        elif line.startswith("Project:"):
            project = line.split(":", 1)[1].strip().lower()
    lower = prompt.lower()
    is_hobby_or_private = any(
        tag in project for tag in ("hobby", "games", "playground", "privé", "prive")
    ) or any(
        word in lower
        for word in (
            "prototype",
            "clipart",
            "3d golf",
            "boodschappen",
            "fotoalbum",
            "privé",
            "prive",
        )
    )
    is_explicit_non_urgent = (
        "niet-urgent" in lower
        or "niet urgent" in lower
        or "geen spoed" in lower
        or ("afgerond" in lower and "geen actie" in lower)
    )
    is_explicit_urgent = not is_explicit_non_urgent and (
        any(word in lower for word in ("betaaltermijn", "spoed"))
        or bool(re.search(r"(?<!niet-)(?<!niet )\burgent\b", lower))
        or ("vandaag" in lower and not is_hobby_or_private and "afgerond" not in lower)
        or (
            any(word in lower for word in ("visum", "paspoort"))
            and "afgerond" not in lower
        )
    )
    if is_explicit_urgent:
        return {
            "goal": f"{title} direct afhandelen",
            "state": "Harde deadline of spoedactie vereist",
            "action_for_owner": "Handel dit vandaag direct af",
            "waiting_for_answer": False,
            "ready_for_review_or_settle": False,
            "urgency": "high",
            "reason": "Directe deadline of spoed",
        }
    if (
        "wacht op input" in lower
        or "open vraag:" in lower
        or "waiting for input" in lower
        or "open question:" in lower
    ):
        is_security_or_blocking = any(
            word in lower for word in ("auth", "oauth", "api key", "security", "toegang")
        )
        if is_hobby_or_private or is_explicit_non_urgent:
            wait_urgency = "low"
            wait_reason = "Niet-urgente privévraag of hobbykeuze"
        elif is_security_or_blocking:
            wait_urgency = "high"
            wait_reason = "De agent kan pas verder na kritieke keuze van Alex"
        else:
            wait_urgency = "medium"
            wait_reason = "Open zakelijke beslissing voor Alex"
        return {
            "goal": f"{title} afronden",
            "state": "Wacht op antwoord van Alex",
            "action_for_owner": "Beantwoord de open vraag in de thread",
            "waiting_for_answer": True,
            "ready_for_review_or_settle": False,
            "urgency": wait_urgency,
            "reason": wait_reason,
        }
    if (
        "status: failed" in lower
        or "laatste run: failed" in lower
        or "latest run: failed" in lower
        or "checks: failing" in lower
    ):
        return {
            "goal": f"{title} werkend krijgen",
            "state": "Geblokkeerd door een mislukte run of check",
            "action_for_owner": None
            if is_hobby_or_private
            else "Bekijk de foutmelding en herstart of herstel",
            "waiting_for_answer": False,
            "ready_for_review_or_settle": False,
            "urgency": "low" if is_hobby_or_private else "high",
            "reason": (
                "Hobbyprototype met falende checks"
                if is_hobby_or_private
                else "Er is een fout opgetreden"
            ),
        }
    if ("open pr's:" in lower or "open prs:" in lower) and (
        "status: completed" in lower
        or "klaar voor review" in lower
        or "ready for review" in lower
    ):
        return {
            "goal": f"{title} opleveren",
            "state": "Klaar voor review en merge",
            "action_for_owner": None if is_hobby_or_private else "Review en merge de open PR",
            "waiting_for_answer": False,
            "ready_for_review_or_settle": not is_hobby_or_private,
            "urgency": "low" if is_hobby_or_private else "medium",
            "reason": (
                "Hobby-PR zonder prioriteit"
                if is_hobby_or_private
                else "Open PR staat klaar voor review"
            ),
        }
    if "status: completed" in lower:
        return {
            "goal": f"{title} afgerond",
            "state": "Afgehandeld zonder open actie",
            "action_for_owner": None,
            "waiting_for_answer": False,
            "ready_for_review_or_settle": False,
            "urgency": "low",
            "reason": "Volledig afgerond zonder open PR of actie",
        }
    return {
        "goal": f"{title} uitvoeren",
        "state": "Actief in uitvoering",
        "action_for_owner": None,
        "waiting_for_answer": False,
        "ready_for_review_or_settle": False,
        "urgency": "low",
        "reason": "Geen directe actie nodig",
    }


async def serve_responses(reader, writer, headers, responses_count, expect_responses_model=None):
    check_key(headers, "responses")
    body = json.loads(await reader.readexactly(int(headers.get("content-length", "0"))))
    report["responses_requests"] += 1
    model = body.get("model")
    report["responses_models"].append(model)
    if not isinstance(model, str) or not model.strip():
        problem(f"responses: model was {model!r}")
    elif expect_responses_model and model != expect_responses_model:
        problem(f"responses: expected model {expect_responses_model!r}, got {model!r}")
    instructions = body.get("instructions") or ""
    if "<owner_memory>" in instructions and "</owner_memory>" in instructions:
        report["responses_with_memory"] += 1
    prompt = body.get("input")
    if not isinstance(prompt, str) or not prompt.strip():
        problem("responses: input missing or empty")
        prompt = ""
    fmt = ((body.get("text") or {}).get("format")) or {}
    if fmt.get("type") != "json_schema":
        problem(f"responses: text.format.type was {fmt.get('type')!r}")
    card_json = json.dumps(mock_card_for(prompt), ensure_ascii=False)
    payload = json.dumps(
        {
            "id": f"resp_summary_mock_{report['responses_requests']}",
            "object": "response",
            "status": "completed",
            "model": model if isinstance(model, str) and model.strip() else "gpt-6-luna",
            "output": [
                {
                    "id": f"msg_summary_mock_{report['responses_requests']}",
                    "type": "message",
                    "role": "assistant",
                    "status": "completed",
                    "content": [{"type": "output_text", "text": card_json}],
                }
            ],
            "usage": {"input_tokens": 180, "output_tokens": 55, "total_tokens": 235},
        },
        ensure_ascii=False,
    ).encode()
    writer.write(
        b"HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nConnection: close\r\n"
        + f"Content-Length: {len(payload)}\r\n\r\n".encode()
        + payload
    )
    await writer.drain()
    writer.close()
    if responses_count is not None and report["responses_requests"] >= responses_count:
        done.set()


# ----------------------------------------------------------------------- live


async def ws_read(reader, writer):
    """Returns the next text message, or None when the peer closed."""
    message = b""
    while True:
        head = await reader.readexactly(2)
        fin, opcode = head[0] & 0x80, head[0] & 0x0F
        masked, length = head[1] & 0x80, head[1] & 0x7F
        if length == 126:
            length = struct.unpack(">H", await reader.readexactly(2))[0]
        elif length == 127:
            length = struct.unpack(">Q", await reader.readexactly(8))[0]
        if not masked:
            problem("live: client frame was not masked")
        mask = await reader.readexactly(4) if masked else b"\0\0\0\0"
        payload = bytes(b ^ mask[i % 4] for i, b in enumerate(await reader.readexactly(length)))
        if opcode == 0x8:
            return None
        if opcode == 0x9:
            writer.write(bytes([0x8A, len(payload)]) + payload)
            continue
        if opcode == 0xA:
            continue
        if opcode == 0x2:
            problem("live: client sent a binary frame; events must be JSON text")
        message += payload
        if fin:
            return message.decode()


def ws_send(writer, event):
    payload = json.dumps(event).encode()
    if len(payload) < 126:
        head = bytes([0x81, len(payload)])
    elif len(payload) < 65536:
        head = bytes([0x81, 126]) + struct.pack(">H", len(payload))
    else:
        head = bytes([0x81, 127]) + struct.pack(">Q", len(payload))
    writer.write(head + payload)


def tone(milliseconds):
    samples = 24000 * milliseconds // 1000
    pcm = b"".join(
        struct.pack("<h", int(3000 * math.sin(2 * math.pi * 440 * n / 24000))) for n in range(samples)
    )
    return base64.b64encode(pcm).decode()


def known_project(request, instructions):
    """The id of the one project in the backend instructions that the request names."""
    found = set()
    for line in instructions.splitlines():
        name, separator, project_id = line.removeprefix("- ").rpartition(" = ")
        # An id is one word with a digit; the rules above the table are sentences.
        if line.startswith("- ") and separator and re.fullmatch(r"(?=.*\d)[\w:-]+", project_id):
            if re.search(rf"\b{re.escape(name.lower())}\b", request.lower()):
                found.add(project_id)
    return found.pop() if len(found) == 1 else None


def max_bpe_tokens(text):
    """Tokenizer-independent upper bound for any byte-level BPE tokenizer.

    Byte-level BPE tokenizers (o200k_base, cl100k_base, etc.) emit at most one
    token per UTF-8 byte, so `len(text.encode('utf-8'))` is a strict upper bound
    regardless of Unicode script or adversarial character sequences.
    """
    return len(text.encode("utf-8"))


def plan(request, instructions=""):
    """The rounds of function calls the pretend backend model makes for a request.

    Like a real model that follows its instructions, it looks a project up only
    when the instructions do not give its id.
    """
    text = request.lower()
    project_id = known_project(request, instructions)
    launch = [("t3_thread_launch", {"projectId": project_id or "mock-project", "title": "Proef", "message": request})]
    triage_args = {"projectId": project_id} if project_id else {}
    table = [
        (("hoeveel threads", "aantal threads"), [[("t3_thread_list", {"allProjects": True, "includeSubagents": False, "settled": False, "snoozed": False, "limit": 1})]]),
        (("triage", "focussen", "focus", "overzicht", "dringend", "prioriteit", "wacht op mij"), [[("t3_triage", triage_args)]]),
        (("merge pr", "merge pull", "samenvoegen"), [[("pull_request_list", {})], [("pull_request_merge", {"number": 1, "expectedHeadSha": "0000000"})]]),
        (("forceer", "geforceerd stop"), [[("t3_thread_list", {"allProjects": True, "limit": 3})], [("t3_thread_force_stop", {"threadId": "mock-thread", "runId": "mock-run"})]]),
        (("verwijder",), [[("t3_project_list", {})], [("t3_project_delete", {"projectId": "mock-project"})]]),
        (("start", "nieuwe thread"), [launch] if project_id else [[("t3_project_list", {})], launch]),
        (("projecten en threads",), [[("t3_project_list", {}), ("t3_thread_list", {"allProjects": True, "limit": 3})]]),
        (("projecten",), [[("t3_project_list", {})]]),
        (("threads",), [[("t3_thread_list", {"allProjects": True, "limit": 5})]]),
    ]
    for words, rounds in table:
        if any(word in text for word in words):
            return [[{"name": name, "arguments": arguments} for name, arguments in calls] for calls in rounds]
    return []


async def serve_live(
    reader,
    writer,
    headers,
    spoken_request,
    calls_option,
    expect_service_tier=None,
    expect_initial_thinking=False,
):
    check_key(headers, "live")
    accept = base64.b64encode(hashlib.sha1((headers["sec-websocket-key"] + WS_GUID).encode()).digest())
    writer.write(
        b"HTTP/1.1 101 Switching Protocols\r\nUpgrade: websocket\r\nConnection: Upgrade\r\n"
        b"Sec-WebSocket-Accept: " + accept + b"\r\n\r\n"
    )
    counter = iter(range(1, 1_000_000))
    clock = asyncio.get_running_loop().time
    started_at = clock()

    def now_ms():
        return int((clock() - started_at) * 1000)

    def send(event):
        ws_send(writer, {"event_id": f"evt_mock_{next(counter)}", **event})

    first = await ws_read(reader, writer)
    start = json.loads(first) if first else {}
    session = start.get("session") or {}
    delegation = session.get("delegation") or {}
    backend = delegation.get("responses") or {}
    tools = backend.get("tools")
    instructions = backend.get("instructions") or ""
    rounds = json.loads(calls_option) if calls_option else plan(spoken_request, instructions)
    # What the backend model reads before every response.
    report["tools_characters"] = len(json.dumps(tools, ensure_ascii=False, separators=(",", ":")))
    report["backend_instructions_characters"] = len(instructions)
    expectations = [
        (start.get("type") == "session.start", "first message was not session.start"),
        (session.get("model") == "gpt-live-1.1", f"model was {session.get('model')!r}"),
        (bool(session.get("instructions")), "instructions missing"),
        (
            (session.get("audio") or {}).get("format") == {"type": "audio/pcm", "rate": 24000},
            f"audio.format was {(session.get('audio') or {}).get('format')!r}",
        ),
        (delegation.get("type") == "responses", f"delegation.type was {delegation.get('type')!r}"),
        (bool(backend.get("model")), "delegation.responses.model missing"),
        (bool(backend.get("instructions")), "delegation.responses.instructions missing"),
        (isinstance(tools, list) and len(tools) > 0, "delegation.responses.tools missing or empty"),
    ]
    names = set()
    for tool in tools if isinstance(tools, list) else []:
        name = tool.get("name") if isinstance(tool, dict) else None
        if not isinstance(tool, dict) or tool.get("type") != "function" or not name:
            expectations.append((False, f"tool is not a named function: {str(tool)[:80]!r}"))
            continue
        if name in names:
            expectations.append((False, f"tool {name!r} offered twice"))
        names.add(name)
        parameters = tool.get("parameters")
        if not isinstance(parameters, dict) or parameters.get("type") != "object":
            expectations.append((False, f"tool {name!r}: parameters is not a JSON Schema object"))
        if tool.get("strict") not in (None, False):
            expectations.append((False, f"tool {name!r}: strict must be off for T3 Code's schemas"))
    report["tools_offered"] = len(names)
    report["backend_model"] = backend.get("model")
    service_tier = backend.get("service_tier")
    report["service_tier"] = service_tier
    if "service_tier" in backend:
        expectations.append(
            (
                service_tier is None
                or (isinstance(service_tier, str) and service_tier in VALID_SERVICE_TIERS),
                f"delegation.responses.service_tier was {service_tier!r}",
            )
        )
    if expect_service_tier is not None:
        if expect_service_tier.lower() == "none":
            expectations.append(
                (
                    "service_tier" not in backend,
                    f"expected service_tier omitted, got {service_tier!r}",
                )
            )
        else:
            expectations.append(
                (
                    service_tier == expect_service_tier,
                    f"expected service_tier {expect_service_tier!r}, got {service_tier!r}",
                )
            )
    for calls in rounds:
        for call in calls:
            if call["name"] not in names:
                problem(f"scenario calls {call['name']!r}, which was not offered")
    for ok, text in expectations:
        if not ok:
            problem(f"session.start: {text}")
    report["session_start_ok"] = all(ok for ok, _ in expectations)
    report["greeting_in_input"] = any(
        item.get("role") == "developer" for item in session.get("input") or [] if isinstance(item, dict)
    )
    send(
        {
            "type": "session.started",
            "client_event_id": start.get("event_id"),
            "session": {"id": "live_mock_1", "status": "active", **session},
        }
    )

    delegation_started = False

    async def script():
        nonlocal delegation_started
        await asyncio.sleep(0.3)
        send({"type": "session.output_transcript.delta", "delta": "Hoi Alex, ", "start_ms": now_ms(), "end_ms": now_ms() + 300})
        for _ in range(3):
            send({"type": "session.output_audio.delta", "delta": tone(200)})
        send({"type": "session.output_transcript.delta", "delta": "wat kan ik doen?", "start_ms": now_ms(), "end_ms": now_ms() + 300})
        await asyncio.sleep(1.2)
        words = spoken_request.split(" ")
        half = max(len(words) // 2, 1)
        first_part, second_part = " ".join(words[:half]) + " ", " ".join(words[half:])
        send({"type": "session.input_transcript.delta", "delta": first_part, "start_ms": now_ms() - 600, "end_ms": now_ms() - 300})
        if rounds:
            delegation_started = True
            send({"type": "session.delegation.created", "offset_ms": now_ms(), "delegation": {"id": DELEGATION_ID, "type": "delegation", "target": "responses", "response_id": "resp_mock_1"}})
        # Transcript delivery is uneven: the rest of the request lands after the delegation event.
        await asyncio.sleep(0.15)
        if second_part:
            send({"type": "session.input_transcript.delta", "delta": second_part, "start_ms": now_ms() - 400, "end_ms": now_ms() - 150})
        if rounds:
            await backend_round(0)

    backend_state = {"round": -1, "pending": set(), "completed": False, "continued": False, "call": 0}

    def nested(event):
        send({"type": "response.event", "delegation_id": DELEGATION_ID, "event": event})

    def snapshot(response_id, status, usage=None):
        # Lifecycle snapshots carry no output, tools or instructions (see the docs).
        return {"id": response_id, "object": "response", "status": status, "output": [], "tools": [], "instructions": None, **({"usage": usage} if usage else {})}

    async def backend_round(index):
        response_id = f"resp_mock_{index + 1}"
        report["backend_responses"] = index + 1
        backend_state.update(round=index, pending=set(), completed=False, continued=False, had_calls=index < len(rounds))
        nested({"type": "response.created", "sequence_number": 0, "response": snapshot(response_id, "in_progress")})
        usage_now = {
            "input_tokens": 11800,
            "input_tokens_details": {"cached_tokens": 9200},
            "output_tokens": 40,
            "total_tokens": 11840,
        }
        if index >= len(rounds):
            outputs = "; ".join(entry["output"][:160] for entry in report["function_outputs"][-2:])
            nested({"type": "response.output_text.delta", "sequence_number": 1, "item_id": "msg_mock", "output_index": 0, "content_index": 0, "delta": outputs, "logprobs": []})
            nested({"type": "response.completed", "sequence_number": 2, "response": snapshot(response_id, "completed", usage_now)})
            backend_state["completed"] = True
            report["backend_finished"] = True
            # GPT-Live now speaks the backend's answer.
            send({"type": "session.output_transcript.delta", "delta": outputs[:200], "start_ms": now_ms(), "end_ms": now_ms() + 400})
            send({"type": "session.output_audio.delta", "delta": tone(200)})
            return
        for position, call in enumerate(rounds[index]):
            backend_state["call"] += 1
            call_id = f"call_mock_{backend_state['call']}"
            backend_state["pending"].add(call_id)
            report["function_calls"].append({"call_id": call_id, "name": call["name"]})
            nested({"type": "response.output_item.done", "sequence_number": position + 1, "output_index": position, "item": {"type": "function_call", "id": f"fc_mock_{backend_state['call']}", "call_id": call_id, "name": call["name"], "arguments": json.dumps(call["arguments"]), "status": "completed"}})
            await asyncio.sleep(0.05)
        # The terminal event trails the calls, so a fast client result arrives first.
        await asyncio.sleep(0.4)
        nested({"type": "response.completed", "sequence_number": 99, "response": snapshot(response_id, "completed", usage_now)})
        backend_state["completed"] = True
        if backend_state["continued"] and not backend_state["pending"]:
            await backend_round(index + 1)

    async def usage():
        seconds = 0
        while True:
            await asyncio.sleep(1)
            seconds += 1
            report["usage_seconds"] = seconds
            send({"type": "session.usage.updated", "usage": {"seconds": seconds}, "context_window": {"usage_ratio": 0.01}})

    tasks = [asyncio.create_task(script()), asyncio.create_task(usage())]
    try:
        while True:
            raw = await ws_read(reader, writer)
            if raw is None:
                if not report["close_requested"]:
                    problem("live: socket closed without session.close")
                break
            event = json.loads(raw)
            kind = event.get("type")
            if kind == "session.input_audio.append":
                data = base64.b64decode(event.get("audio", ""), validate=True)
                if len(data) % 2:
                    problem("live: audio append with an odd byte count")
                report["audio_append_events"] += 1
                report["audio_bytes"] += len(data)
                if any(data):
                    count = len(data) // 2
                    loudest = max(abs(sample) for sample in struct.unpack(f"<{count}h", data[: count * 2]))
                    report["audio_peak"] = max(report.get("audio_peak", 0), loudest)
                    report["audible_append_events"] = report.get("audible_append_events", 0) + 1
            elif kind in ("session.commentary.append", "session.thinking.append", "session.instructions.append"):
                content, delegation = event.get("content"), event.get("delegation_id", "missing")
                if not isinstance(content, str):
                    problem(f"{kind}: content was not a string")
                    content = ""
                if delegation not in (None, DELEGATION_ID):
                    problem(f"{kind}: delegation_id {delegation!r} is unknown")
                if not event.get("event_id"):
                    problem(f"{kind}: event_id missing")
                # 500 tokens per append (server limit). Because any byte-level BPE
                # tokenizer emits at most 1 token per UTF-8 byte, utf8_bytes <= 500
                # is an independent guarantee that the payload fits the 500-token cap.
                utf8_bytes = max_bpe_tokens(content)
                if utf8_bytes > 500:
                    problem(
                        f"{kind}: content of {utf8_bytes} UTF-8 bytes ({len(content)} chars) can exceed the 500-token append limit"
                    )
                bucket = "commentary" if kind == "session.commentary.append" else "thinking"
                if kind != "session.instructions.append":
                    report[bucket].append(
                        {"delegation_id": delegation, "content": content, "utf8_bytes": utf8_bytes}
                    )
                if kind == "session.thinking.append" and not delegation_started:
                    if delegation is not None:
                        problem(
                            f"{kind}: initial startup briefing must use delegation_id null, got {delegation!r}"
                        )
                    if not content.startswith("Let op:"):
                        report["initial_thinking_count"] += 1
                        if report["initial_thinking_count"] > 1:
                            problem("session.thinking.append: expected at most one initial startup briefing")
                send({"type": kind + "ed", "client_event_id": event.get("event_id"), "start_ms": now_ms(), "end_ms": now_ms() + 200})
                if kind == "session.commentary.append":
                    send({"type": "session.output_transcript.delta", "delta": content[:60], "start_ms": now_ms(), "end_ms": now_ms() + 400})
                    send({"type": "session.output_audio.delta", "delta": tone(200)})
            elif kind == "response.item.create":
                item = event.get("item") or {}
                call_id, output = item.get("call_id"), item.get("output")
                if item.get("type") != "function_call_output":
                    problem(f"response.item.create: item type {item.get('type')!r}")
                elif call_id not in backend_state["pending"]:
                    problem(f"response.item.create: call_id {call_id!r} is unknown or already answered")
                elif not isinstance(output, str):
                    problem("response.item.create: output was not a string")
                else:
                    backend_state["pending"].discard(call_id)
                    report["function_outputs"].append({"call_id": call_id, "output": output[:600], "tail": output[-200:], "characters": len(output)})
            elif kind == "response.create":
                report["response_creates"] += 1
                if backend_state["round"] < 0 or backend_state["continued"] or not backend_state.get("had_calls"):
                    problem("response.create: nothing was waiting for a continuation")
                elif backend_state["pending"]:
                    problem(f"response.create: {len(backend_state['pending'])} function result(s) still missing")
                    send({"type": "error", "error": {"type": "invalid_request_error", "code": "function_call_outputs_required", "message": "Function call outputs are required.", "client_event_id": event.get("event_id")}})
                else:
                    backend_state["continued"] = True
                    if backend_state["completed"]:
                        tasks.append(asyncio.create_task(backend_round(backend_state["round"] + 1)))
            elif kind in ("session.input_audio.mute", "session.input_audio.unmute"):
                send({"type": kind + "d", "client_event_id": event.get("event_id")})
            elif kind == "session.close":
                report["close_requested"] = True
                if expect_initial_thinking and report["initial_thinking_count"] != 1:
                    problem(
                        f"expected 1 initial session.thinking.append after session.started, got {report['initial_thinking_count']}"
                    )
                if rounds and not report.get("backend_finished"):
                    problem("session closed before the backend got every function result and its continuation")
                send(
                    {
                        "type": "session.closed",
                        "client_event_id": event.get("event_id"),
                        "reason": "close_requested",
                        "session": {"id": "live_mock_1", "status": "active", **session},
                        "usage": {"seconds": report.get("usage_seconds", 0)},
                    }
                )
                await writer.drain()
                break
            else:
                problem(f"live: unexpected client event {kind!r}")
                send({"type": "error", "error": {"type": "invalid_request_error", "code": "unknown_event", "message": f"Unknown event {kind}", "client_event_id": event.get("event_id")}})
    except (asyncio.IncompleteReadError, ConnectionError):
        if not report["close_requested"]:
            problem("live: connection dropped without session.close")
    finally:
        for task in tasks:
            task.cancel()
        writer.close()
        done.set()


async def main():
    global done, predicate_probability
    parser = argparse.ArgumentParser()
    parser.add_argument("--request", default="Welke projecten heb ik in T3 Code?")
    parser.add_argument("--calls", help="JSON list of rounds, each a list of {name, arguments}")
    parser.add_argument("--predicate", type=float, default=0.91, help="probability for every Decisions predicate")
    parser.add_argument(
        "--expect-service-tier",
        help="expected delegation.responses.service_tier (use 'none' to require omission)",
    )
    parser.add_argument(
        "--expect-initial-thinking",
        action="store_true",
        help="require exactly one initial session.thinking.append within 500 tokens after session.started",
    )
    parser.add_argument("--port", type=int, default=0)
    parser.add_argument(
        "--responses-count",
        type=int,
        default=None,
        help="exit cleanly after serving this many POST /v1/responses requests",
    )
    parser.add_argument(
        "--expect-responses-model",
        default=None,
        help="optional expected model for POST /v1/responses requests",
    )
    args = parser.parse_args()
    predicate_probability = args.predicate
    done = asyncio.Event()

    async def handle(reader, writer):
        try:
            method, path, headers = await read_head(reader)
            if headers.get("upgrade", "").lower() == "websocket":
                if path != "/v1/live/sessions":
                    problem(f"live: path was {path!r}")
                await serve_live(
                    reader,
                    writer,
                    headers,
                    args.request,
                    args.calls,
                    args.expect_service_tier,
                    args.expect_initial_thinking,
                )
            elif method == "POST" and path == "/v1/decisions":
                await serve_decisions(reader, writer, headers)
            elif method == "POST" and path == "/v1/responses":
                await serve_responses(
                    reader,
                    writer,
                    headers,
                    args.responses_count,
                    args.expect_responses_model,
                )
            else:
                problem(f"unexpected request {method} {path}")
                writer.write(b"HTTP/1.1 404 Not Found\r\nContent-Length: 0\r\n\r\n")
                writer.close()
        except Exception as error:  # report, never crash the run
            problem(f"mock error: {type(error).__name__}: {error}")

    server = await asyncio.start_server(handle, "127.0.0.1", args.port)
    print(f"PORT {server.sockets[0].getsockname()[1]}", flush=True)
    await done.wait()
    await asyncio.sleep(0.3)
    server.close()
    print(json.dumps(report, ensure_ascii=False, indent=1))
    sys.exit(1 if report["problems"] else 0)


asyncio.run(main())

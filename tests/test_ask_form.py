"""omp 19's ask tool sends its HTML form as one `form` request; a chat answers it card by card."""

from __future__ import annotations

import asyncio
import sys
import textwrap
import threading
import time

from test_ask_flow import DialogClient, FakeSurface, _agent, _config

from ompwire import ask_form
from ompwire.rpc import AgentClient, PromptResult

FORM = """
<form>
  <p>Sessions live in memory and are lost on restart.</p>
  <fieldset>
    <legend>Session store</legend>
    <label><input type="radio" name="store" value="sqlite" checked> SQLite: one file</label>
    <label><input type="radio" name="store" value="redis"> Redis: shared</label>
  </fieldset>
  <label>Session lifetime (days) <input type="number" name="ttl_days" value="30" min="1"></label>
  <p>Which extras?</p>
  <label><input type="checkbox" name="extras" value="ci"> CI</label>
  <label><input type="checkbox" name="extras" value="docs"> Docs</label>
  <input type="hidden" name="ticket" value="APP-1">
</form>
"""


# ------------------------------------------------------------------------- parsing

def test_parse_reads_groups_text_hidden_and_questions():
    form = ask_form.parse(FORM)
    store, ttl, extras = form.fields
    assert (store.kind, store.name, [o.value for o in store.options]) == \
        ("choice", "store", ["sqlite", "redis"])
    assert store.other, "a radio group of two options gets omp's free-text Other answer"
    assert form.question(store) == "Session store"
    assert "Sessions live in memory" in form.context(store)
    assert (ttl.kind, ttl.type, form.question(ttl)) == ("text", "number", "Session lifetime (days)")
    assert extras.array and form.question(extras) == "Which extras?"
    assert ask_form.defaults(form) == {"ticket": "APP-1", "store": "sqlite", "ttl_days": 30,
                                       "extras": []}


def test_parse_select_lone_checkbox_and_booldeck():
    form = ask_form.parse("""
      <form><label>Env <select name="env"><option>dev</option><option selected>prod</option>
      </select></label>
      <label><input type="checkbox" name="force" value="yes"> Force push</label></form>""")
    env, force = form.fields
    assert env.select and not env.other and ask_form.defaults(form)["env"] == "prod"
    assert force.flag and form.question(force) == "Force push"
    assert "force" not in ask_form.defaults(form), "an unchecked lone checkbox submits nothing"

    deck = ask_form.parse("""<form><booldeck yes="Fix" no="Ignore">
      <card name="n1"><p>N+1 queries in /orders</p><p>three per row</p></card>
      </booldeck></form>""")
    (card,) = deck.cards
    assert (card.name, card.question, card.context, card.yes, card.no) == \
        ("n1", "N+1 queries in /orders", "three per row", "Fix", "Ignore")


def test_field_error_mirrors_omps_checks():
    form = ask_form.parse('<form><input type="number" name="n" min="1" max="5" required>'
                          '<input type="email" name="e"></form>')
    n, e = form.fields
    assert ask_form.field_error(n, None) == "an answer is required"
    assert ask_form.field_error(n, 9) == "must be at most 5"
    assert ask_form.field_error(n, 3) == ""
    assert ask_form.field_error(e, "not-mail") == "enter an email address"
    assert ask_form.field_error(e, "") == "", "an optional empty field is fine"


# ------------------------------------------------------------------------- the engine

class FormClient(DialogClient):
    """prompt() opens one `form` request and records the reply, as omp 19 does."""

    def __init__(self, html):
        super().__init__()
        self.html = html

    def prompt(self, _text, images=None, timeout=900.0):
        self.bodies.append(self.on_dialog({"method": "form", "id": "f1", "html": self.html}))
        return PromptResult(stop_reason="end_turn", usage={}, text="done", updates=[])


def _run_form(tmp_path, html, answers, *, timeout=None, before=None):
    """Answer each card with the next of `answers` (int taps an option, str is typed, None
    skips); returns (bodies, surface)."""
    surface = FakeSurface()
    client = FormClient(html)
    config = _config(tmp_path, approval_timeout=timeout)

    async def go():
        agent = _agent(surface, client, config)
        task = asyncio.create_task(asyncio.to_thread(client.prompt, "choose"))
        seen: set[str] = set()
        for answer in answers:
            for _ in range(500):
                token = next(iter(agent._ask_slots), None)
                if token is not None and token not in seen:
                    break
                await asyncio.sleep(0.01)
            else:
                raise AssertionError("the card never reached the chat")
            seen.add(token)
            await asyncio.sleep(0.05)
            if before is not None:
                before(agent)
            if answer is None:
                await agent.answer_ask(None, skip=True)
            elif isinstance(answer, int):
                await agent.answer_ask(None, option_index=answer)
            else:
                await agent.answer_ask(answer)
        await asyncio.wait_for(task, 5)

    asyncio.run(go())
    return client.bodies, surface


def test_a_form_is_asked_card_by_card_and_submitted_as_data(tmp_path):
    """The stall seen on 2026-12-11: omp 19 sent `form`, ompwire never answered, and the turn
    waited forever with nothing on screen. Each control now reaches the chat as a card."""
    bodies, surface = _run_form(tmp_path, FORM, [1, "14", "ci, Docs"])
    assert bodies == [{"data": {"ticket": "APP-1", "store": "redis", "ttl_days": 14,
                                "extras": ["ci", "docs"]}}]
    assert [options for options, _ in surface.cards] == [
        ["SQLite: one file", "Redis: shared"], [], ["CI", "Docs"]]
    assert surface.cards[0][1].endswith("Session store")
    assert "Sessions live in memory" in surface.cards[0][1]


def test_skipping_keeps_the_preset_and_other_text_answers_a_group(tmp_path):
    bodies, _ = _run_form(tmp_path, FORM, ["MySQL 8", None, None])
    assert bodies == [{"data": {"ticket": "APP-1", "store": "MySQL 8", "ttl_days": 30,
                                "extras": []}}]


def test_an_invalid_answer_is_asked_again_instead_of_failing_the_ask(tmp_path):
    """omp fails the whole ask on a value it refuses, with no second round."""
    html = '<form><label>Days <input type="number" name="d" min="1" required></label></form>'
    bodies, surface = _run_form(tmp_path, html, ["0", "seven", "7"])
    assert bodies == [{"data": {"d": 7}}]
    assert "must be at least 1" in surface.cards[1][1]
    assert "enter a number" in surface.cards[2][1]


def test_skipping_a_required_empty_field_reports_it_unanswered(tmp_path):
    html = '<form><label>Name <input name="who" required></label></form>'
    bodies, _ = _run_form(tmp_path, html, [None])
    assert bodies == [{"cancelled": True, "timedOut": True}]


def test_booldeck_cards_answer_true_false_or_nothing(tmp_path):
    html = """<form><booldeck><card name="a"><p>Fix A?</p></card>
      <card name="b"><p>Fix B?</p></card><card name="c"><p>Fix C?</p></card></booldeck></form>"""
    bodies, surface = _run_form(tmp_path, html, [0, "no", None])
    assert bodies == [{"data": {"a": True, "b": False}}]
    assert surface.cards[0] == (["Yes", "No"], "Fix A?")


def test_a_timeout_submits_the_answers_given_and_the_presets_of_the_rest(tmp_path):
    """A `timedOut` reply makes omp submit the presets only, dropping what was answered."""
    bodies, _ = _run_form(tmp_path, FORM, [1], timeout=0.6)
    assert bodies == [{"data": {"ticket": "APP-1", "store": "redis", "ttl_days": 30,
                                "extras": []}}]


def test_a_timeout_on_a_required_empty_field_reports_it_unanswered(tmp_path):
    html = '<form><label>Name <input name="who" required></label></form>'
    surface = FakeSurface()
    client = FormClient(html)
    config = _config(tmp_path, approval_timeout=0.4)

    async def go():
        _agent(surface, client, config)
        await asyncio.wait_for(asyncio.to_thread(client.prompt, "x"), 5)

    asyncio.run(go())
    assert client.bodies == [{"cancelled": True, "timedOut": True}]


def test_omps_cancel_closes_the_open_card(tmp_path):
    """/stop aborts the turn and omp withdraws the form with `cancel`; the card must close,
    or the next message would be taken as the answer to a question nobody reads."""
    surface = FakeSurface()
    client = FormClient(FORM)
    config = _config(tmp_path, approval_timeout=30)

    async def go():
        agent = _agent(surface, client, config)
        task = asyncio.create_task(asyncio.to_thread(client.prompt, "x"))
        while agent.pending_ask is None:
            await asyncio.sleep(0.01)
        assert agent._on_dialog({"method": "cancel", "targetId": "f1"}) is None
        await asyncio.wait_for(task, 5)
        await asyncio.sleep(0.05)
        assert agent.pending_ask is None

    asyncio.run(go())
    assert client.bodies == [{"cancelled": True}]
    assert surface.retired


# ------------------------------------------------------------------------- the wire

FORM_OMP = textwrap.dedent("""
    import json, sys
    def send(frame):
        sys.stdout.write(json.dumps(frame) + "\\n"); sys.stdout.flush()
    send({"type": "ready"})
    for line in sys.stdin:
        msg = json.loads(line)
        if msg.get("type") == "extension_ui_response":
            send({"type": "prompt_result", "id": "turn", "status": "completed",
                  "answer": msg})
            continue
        if msg.get("type") != "prompt":
            send({"type": "response", "id": msg.get("id"), "command": msg.get("type"),
                  "success": True, "data": {}})
            continue
        send({"type": "response", "id": msg["id"], "command": "prompt", "success": True,
              "data": {}})
        send({"type": "extension_ui_request", "id": "f9", "method": "form",
              "html": "<form><input name='x'></form>"})
""")


def test_the_client_hands_a_form_request_to_the_dialog_callback(tmp_path):
    """The reader used to drop `form` as a presentation frame, so it was never answered."""
    script = tmp_path / "omp.py"
    script.write_text(FORM_OMP)
    seen: list[dict] = []
    answered = threading.Event()

    def on_dialog(frame):
        seen.append(frame)
        answered.set()
        return {"data": {"x": "hi"}}

    client = AgentClient(command=sys.executable, args=[str(script)], startup_timeout=10,
                         on_dialog=on_dialog)
    try:
        client.start()
        client._write({"id": "turn", "type": "prompt", "message": "go"})
        assert answered.wait(5), "the form request never reached the dialog callback"
        time.sleep(0.2)
    finally:
        client.close()
    assert seen[0]["method"] == "form" and seen[0]["id"] == "f9"

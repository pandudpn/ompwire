"""The HTML form omp's `ask` tool sends, read so a chat can answer it one question at a time.

Since omp 19 an RPC host gets the whole form in one `form` request (`html`) and must answer
with the submitted `data`, keyed by control name the way a browser submits a form. A chat has
no form renderer, so the engine asks each named control as its own question card; this module
turns the HTML into those questions and validates the answers the way omp will, since an
invalid `data` reply fails the whole ask instead of asking again.

The rules mirror omp's own parser (`packages/coding-agent/src/tools/html-form/`): radio and
checkbox groups by type and name, `<select>`, text inputs and textareas, hidden inputs, a lone
checkbox as a yes/no flag, and `<booldeck>` cards as yes/no questions. A field's question is
its own label, else the text right before it, else its fieldset legend, else its name.
"""

from __future__ import annotations

import math
import re
from dataclasses import dataclass, field
from html.parser import HTMLParser
from typing import Any

FormValue = str | int | float | bool | list[str]

_VOID = frozenset({"area", "base", "br", "col", "embed", "hr", "img", "input", "link", "meta",
                   "param", "source", "track", "wbr"})
_SKIPPED = frozenset({"button", "head", "iframe", "link", "meta", "noscript", "script", "style",
                      "template", "title", "svg"})
_BLOCK = frozenset({"address", "article", "aside", "blockquote", "dd", "details", "div", "dl",
                    "dt", "figure", "figcaption", "footer", "header", "li", "main", "nav", "p",
                    "section", "tr", "td", "th", "table", "thead", "tbody", "tfoot"})
_HEADING = frozenset({"h1", "h2", "h3", "h4", "h5", "h6", "summary"})
_IGNORED_INPUTS = frozenset({"button", "file", "image", "reset", "submit"})
# a tag left open closes when one of these starts beside it, as browsers do
_AUTO_CLOSE = {"option": {"option"}, "li": {"li"}, "p": {"p", "div", "ul", "ol", "table",
                                                         "fieldset", "form", "pre"}}


@dataclass
class _Node:
    tag: str
    attrs: dict[str, str] = field(default_factory=dict)
    children: list[_Node | str] = field(default_factory=list)

    def find_all(self, tags: frozenset[str] | set[str]) -> list[_Node]:
        found: list[_Node] = []
        for child in self.children:
            if isinstance(child, _Node):
                if child.tag in tags:
                    found.append(child)
                found.extend(child.find_all(tags))
        return found

    def text(self) -> str:
        return "".join(c if isinstance(c, str) else c.text() for c in self.children)


class _TreeBuilder(HTMLParser):
    def __init__(self) -> None:
        super().__init__(convert_charrefs=True)
        self.root = _Node("#root")
        self.stack = [self.root]

    def handle_starttag(self, tag: str, attrs: list[tuple[str, str | None]]) -> None:
        closes = _AUTO_CLOSE.get(self.stack[-1].tag)
        if closes and tag in closes:
            self.stack.pop()
        node = _Node(tag, {k.lower(): (v if v is not None else "") for k, v in attrs})
        self.stack[-1].children.append(node)
        if tag not in _VOID:
            self.stack.append(node)

    def handle_startendtag(self, tag: str, attrs: list[tuple[str, str | None]]) -> None:
        node = _Node(tag, {k.lower(): (v if v is not None else "") for k, v in attrs})
        self.stack[-1].children.append(node)

    def handle_endtag(self, tag: str) -> None:
        for index in range(len(self.stack) - 1, 0, -1):
            if self.stack[index].tag == tag:
                del self.stack[index:]
                return

    def handle_data(self, data: str) -> None:
        self.stack[-1].children.append(data)


@dataclass
class Option:
    value: str
    label: str
    checked: bool = False
    disabled: bool = False


@dataclass(eq=False)
class Field:
    """A radio/checkbox group or `<select>` (`kind="choice"`), or a text input/textarea."""

    kind: str
    name: str
    label: str = ""
    required: bool = False
    # choice
    multi: bool = False
    select: bool = False
    other: bool = False
    options: list[Option] = field(default_factory=list)
    # text
    type: str = "text"
    value: str = ""
    placeholder: str = ""
    min: float | None = None
    max: float | None = None
    pattern: str | None = None
    minlength: int | None = None
    maxlength: int | None = None

    @property
    def array(self) -> bool:
        """A checkbox group or multi-select reports a list; a lone checkbox one value."""
        return self.kind == "choice" and self.multi and len(self.options) > 1

    @property
    def flag(self) -> bool:
        """A lone checkbox: a yes/no question whose yes submits its value."""
        return self.kind == "choice" and self.multi and len(self.options) == 1


@dataclass(eq=False)
class Card:
    """One yes/no question of a `<booldeck>`; skipping it submits nothing."""

    name: str
    question: str
    context: str
    yes: str
    no: str


@dataclass
class Form:
    fields: list[Field]
    hidden: list[tuple[str, str]]
    cards: list[Card]
    questions: dict[int, str]  # id(field) -> its question
    contexts: dict[int, str]  # id(field) -> the form text around it, for the card

    def question(self, item: Field) -> str:
        return self.questions.get(id(item), item.name)

    def context(self, item: Field) -> str:
        return self.contexts.get(id(item), "")


def _clean(text: str) -> str:
    lines = [" ".join(part.split()) for part in text.split("\n")]
    return "\n".join(line for line in lines if line).strip()


def _number(raw: str | None) -> float | None:
    if raw is None or not raw.strip():
        return None
    try:
        value = float(raw)
    except ValueError:
        return None
    return value if math.isfinite(value) else None


class _FormReader:
    """Walks the tree into sections of text blocks and fields, as omp's FormBuilder does."""

    def __init__(self, root: _Node) -> None:
        self.root = root
        self.sections: list[dict[str, Any]] = [{"title": "", "blocks": []}]
        self.inline: list[str] = []
        self.fields: list[Field] = []
        self.hidden: list[tuple[str, str]] = []
        self.cards: list[Card] = []
        self.groups: dict[tuple[str, str], Field] = {}
        self.depth = 0
        ids = {n.attrs["id"] for n in root.find_all({"input", "select", "textarea"})
               if n.attrs.get("id")}
        self.label_for: dict[str, _Node] = {}
        for label in root.find_all({"label"}):
            target = label.attrs.get("for", "")
            if target in ids and target not in self.label_for:
                self.label_for[target] = label

    @property
    def section(self) -> dict[str, Any]:
        return self.sections[-1]

    def flush(self) -> None:
        text = _clean("".join(self.inline))
        self.inline = []
        if text:
            self.section["blocks"].append(("text", text))

    def walk(self, node: _Node | str) -> None:
        if isinstance(node, str):
            self.inline.append(node)
            return
        tag = node.tag
        if tag in _SKIPPED:
            return
        if tag == "br":
            self.inline.append("\n")
        elif tag == "hr":
            self.flush()
        elif tag in {"input", "select", "textarea"}:
            self.control(node, None)
        elif tag == "label":
            self.label(node)
        elif tag == "fieldset":
            self.fieldset(node)
        elif tag == "booldeck":
            self.deck(node)
        elif tag == "legend":
            self.flush()
            for child in node.children:
                self.walk(child)
            self.flush()
        elif tag in {"ul", "ol"} and not node.find_all({"input", "select", "textarea"}):
            self.flush()
            items = [_clean(self.spans(li)) for li in node.children
                     if isinstance(li, _Node) and li.tag == "li"]
            items = [item for item in items if item]
            if items:
                marks = [f"{i + 1}." if tag == "ol" else "-" for i in range(len(items))]
                self.section["blocks"].append(
                    ("text", "\n".join(f"{m} {item}" for m, item in zip(marks, items, strict=True))))
        elif tag == "pre":
            self.flush()
            text = node.text().lstrip("\n").rstrip()
            if text:
                self.section["blocks"].append(("text", text))
        elif tag == "img":
            alt = node.attrs.get("alt", "").strip()
            if alt:
                self.flush()
                self.section["blocks"].append(("text", f"[image: {alt}]"))
        elif tag in _HEADING or tag in _BLOCK or tag in {"ul", "ol", "form"}:
            self.flush()
            for child in node.children:
                self.walk(child)
            self.flush()
        else:
            for child in node.children:
                self.walk(child)

    def spans(self, node: _Node) -> str:
        """Text of `node` without its controls: a label's own words."""
        parts: list[str] = []

        def visit(child: _Node | str) -> None:
            if isinstance(child, str):
                parts.append(child)
                return
            if child.tag in _SKIPPED or child.tag in {"input", "select", "textarea"}:
                return
            if child.tag == "br":
                parts.append("\n")
                return
            if child.tag == "img":
                parts.append(child.attrs.get("alt", ""))
                return
            if child.tag in _BLOCK or child.tag in _HEADING:
                parts.append(" ")
            for grand in child.children:
                visit(grand)

        for child in node.children:
            visit(child)
        return " ".join("".join(parts).split())

    def label(self, label: _Node) -> None:
        controls = label.find_all({"input", "select", "textarea"})
        if not controls:
            target = label.attrs.get("for", "")
            if target and self.label_for.get(target) is label:
                return
            for child in label.children:
                self.walk(child)
            return
        self.flush()
        text = self.spans(label)
        for control in controls:
            self.control(control, text)

    def fieldset(self, node: _Node) -> None:
        self.flush()
        legend = next((c for c in node.children if isinstance(c, _Node) and c.tag == "legend"),
                      None)
        if self.depth > 0:
            if legend is not None:
                self.walk(legend)
        else:
            title = self.spans(legend) if legend is not None else ""
            if self.section["blocks"] or self.section["title"]:
                self.sections.append({"title": title, "blocks": []})
            else:
                self.section["title"] = title
        self.depth += 1
        for child in node.children:
            if child is not legend:
                self.walk(child)
        self.flush()
        self.depth -= 1
        if self.depth == 0:
            self.sections.append({"title": "", "blocks": []})

    def deck(self, deck: _Node) -> None:
        self.flush()
        yes = " ".join(deck.attrs.get("yes", "").split()) or "Yes"
        no = " ".join(deck.attrs.get("no", "").split()) or "No"
        for card in deck.find_all({"card"}):
            blocks: list[str] = []
            buffer: list[str] = []

            def emit(buffer: list[str] = buffer, blocks: list[str] = blocks) -> None:
                text = _clean("".join(buffer))
                buffer.clear()
                if text:
                    blocks.append(text)

            def visit(node: _Node | str, emit=emit, buffer=buffer, blocks=blocks) -> None:
                if isinstance(node, str):
                    buffer.append(node)
                    return
                if node.tag in _SKIPPED or node.tag in {"input", "select", "textarea", "card"}:
                    return
                if node.tag == "br":
                    buffer.append("\n")
                elif node.tag == "img":
                    alt = node.attrs.get("alt", "").strip()
                    if alt:
                        emit()
                        blocks.append(alt)
                elif node.tag in _BLOCK or node.tag in _HEADING or node.tag in {"ul", "ol", "pre"}:
                    emit()
                    for child in node.children:
                        visit(child)
                    emit()
                else:
                    for child in node.children:
                        visit(child)

            for child in card.children:
                visit(child)
            emit()
            name = card.attrs.get("name", "")
            self.cards.append(Card(
                name=name,
                question=" ".join(blocks[0].split()) if blocks else name,
                context="\n\n".join(blocks[1:]),
                yes=" ".join(card.attrs.get("yes", "").split()) or yes,
                no=" ".join(card.attrs.get("no", "").split()) or no,
            ))

    def detached_label(self, control: _Node) -> str:
        label = self.label_for.get(control.attrs.get("id", ""))
        if label is not None:
            return self.spans(label)
        return " ".join((control.attrs.get("aria-label") or control.attrs.get("title") or "")
                        .split())

    def control(self, control: _Node, wrapping: str | None) -> None:
        self.flush()
        label = wrapping or self.detached_label(control)
        name = control.attrs.get("name", "")
        required = "required" in control.attrs
        if control.tag == "select":
            multi = "multiple" in control.attrs
            options = []
            for option in control.find_all({"option"}):
                text = " ".join(option.text().split())
                options.append(Option(value=option.attrs.get("value", text), label=text,
                                      checked="selected" in option.attrs,
                                      disabled="disabled" in option.attrs))
            if not multi and not any(o.checked for o in options):
                first = next((o for o in options if not o.disabled), None)
                if first is not None:
                    first.checked = True
            self.add(Field(kind="choice", name=name, label=label, required=required, multi=multi,
                           select=True, options=options))
            return
        if control.tag == "textarea":
            self.add(Field(kind="text", name=name, type="textarea",
                           label=label or name.replace("_", " ").replace("-", " "),
                           value=re.sub(r"^\r?\n", "", control.text()),
                           placeholder=" ".join(control.attrs.get("placeholder", "").split()),
                           required=required,
                           minlength=_int(control.attrs.get("minlength")),
                           maxlength=_int(control.attrs.get("maxlength"))))
            return
        kind = control.attrs.get("type", "text").strip().lower() or "text"
        value = control.attrs.get("value")
        if kind == "hidden":
            if name:
                self.hidden.append((name, value or ""))
            return
        if kind in _IGNORED_INPUTS:
            return
        if kind in {"radio", "checkbox"}:
            option = Option(value=value if value is not None else "on",
                            label=label or (value if value is not None else name),
                            checked="checked" in control.attrs,
                            disabled="disabled" in control.attrs)
            group = self.groups.get((kind, name))
            if group is not None:
                group.options.append(option)
                group.required = group.required or required
                return
            group = Field(kind="choice", name=name, required=required, multi=kind == "checkbox",
                          options=[option])
            self.groups[(kind, name)] = group
            self.add(group)
            return
        self.add(Field(kind="text", name=name, type=kind,
                       label=label or name.replace("_", " ").replace("-", " "),
                       value=value or "",
                       placeholder=" ".join(control.attrs.get("placeholder", "").split()),
                       required=required,
                       min=_number(control.attrs.get("min")), max=_number(control.attrs.get("max")),
                       pattern=control.attrs.get("pattern"),
                       minlength=_int(control.attrs.get("minlength")),
                       maxlength=_int(control.attrs.get("maxlength"))))

    def add(self, item: Field) -> None:
        self.fields.append(item)
        self.section["blocks"].append(("field", item))

    def build(self) -> Form:
        for child in self.root.children:
            self.walk(child)
        self.flush()
        for item in self.fields:
            if item.kind == "choice" and not item.select and len(item.options) >= 2:
                item.other = not any(re.match(r"\s*other\b", o.label, re.IGNORECASE)
                                     for o in item.options)
        questions: dict[int, str] = {}
        contexts: dict[int, str] = {}
        pending: list[str] = []
        last: list[str] | None = None
        for section in self.sections:
            title = section["title"].strip()
            if title:
                pending.append(title)
            caption = ""
            for kind, block in section["blocks"]:
                if kind == "field":
                    lone = block.options[0].label if block.flag else ""
                    question = " ".join(
                        (block.label or caption or title or lone or block.name).split())
                    questions[id(block)] = question
                    caption = ""
                    if not block.name:
                        continue
                    own = [part for part in pending if " ".join(part.split()) != question]
                    contexts[id(block)] = own  # type: ignore[assignment]
                    pending, last = [], own
                    continue
                caption = block
                pending.append(block)
        if last is not None:
            last.extend(pending)
        return Form(fields=self.fields, hidden=self.hidden, cards=self.cards, questions=questions,
                    contexts={key: "\n\n".join(parts)  # type: ignore[arg-type]
                              for key, parts in contexts.items()})


def _int(raw: str | None) -> int | None:
    number = _number(raw)
    return int(number) if number is not None else None


def parse(html: str) -> Form:
    """Read the first `<form>` of `html` (the whole document when it has none)."""
    builder = _TreeBuilder()
    builder.feed(html)
    builder.close()
    root = builder.root
    form = next(iter(root.find_all({"form"})), None)
    return _FormReader(form if form is not None else root).build()


# ------------------------------------------------------------------ values, as omp checks them

def choice_value(item: Field, checked: list[int], other: str = "") -> FormValue | None:
    """What a choice field submits for the checked option indices and any "Other" text."""
    typed = other.strip() if item.other else ""
    values = [o.value for i, o in enumerate(item.options) if i in checked and not o.disabled]
    if item.array:
        return [*values, typed] if typed else values
    return typed or (values[0] if values else None)


def text_value(item: Field, text: str) -> FormValue:
    """A number for a non-empty numeric `number`/`range` input, else the text."""
    if item.type in {"number", "range"} and text.strip():
        number = _number(text)
        if number is not None:
            return int(number) if number.is_integer() else number
    return text


def defaults(form: Form) -> dict[str, FormValue]:
    """What the form submits untouched: hidden inputs, preselected options, prefilled text."""
    data: dict[str, FormValue] = dict(form.hidden)
    for item in form.fields:
        if not item.name:
            continue
        if item.kind == "text":
            data[item.name] = text_value(item, item.value)
            continue
        value = choice_value(item, [i for i, o in enumerate(item.options) if o.checked])
        if value is not None:
            data[item.name] = value
    return data


def field_error(item: Field, value: FormValue | None) -> str:
    """Why omp would refuse `value` for `item`; empty when it is acceptable."""
    if item.kind == "choice":
        empty = value is None or (isinstance(value, list) and not value)
        if item.required and empty:
            return "pick at least one" if item.array else "an answer is required"
        return ""
    text = "" if value is None else str(value)
    if not text.strip():
        return "an answer is required" if item.required else ""
    if item.type in {"number", "range"}:
        number = _number(text)
        if number is None:
            return "enter a number"
        if item.min is not None and number < item.min:
            return f"must be at least {item.min:g}"
        if item.max is not None and number > item.max:
            return f"must be at most {item.max:g}"
    if item.minlength is not None and len(text) < item.minlength:
        return f"needs at least {item.minlength} characters"
    if item.maxlength is not None and len(text) > item.maxlength:
        return f"at most {item.maxlength} characters"
    if item.type == "email" and not re.fullmatch(r"[^\s@]+@[^\s@]+", text):
        return "enter an email address"
    if item.type == "url" and not re.match(r"[a-zA-Z][a-zA-Z0-9+.-]*://\S+$", text):
        return "enter a full URL"
    if item.pattern:
        try:
            if re.fullmatch(f"(?:{item.pattern})", text) is None:
                return f"must match {item.pattern[:40]}"
        except re.error:
            pass  # an invalid pattern is ignored, as in the browser
    return ""


def match_option(item: Field, text: str) -> int | None:
    """The enabled option a typed answer names: its label or value, ignoring case."""
    wanted = text.strip().casefold()
    for index, option in enumerate(item.options):
        if not option.disabled and wanted in {option.label.casefold(), option.value.casefold()}:
            return index
    return None

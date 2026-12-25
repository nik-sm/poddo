#!/usr/bin/env python3
"""Claude Code statusLine command. Reads one JSON payload from stdin."""

import json
import os
import sys


def clean(value):
    # Keep session names and paths on one line and strip terminal controls.
    return " ".join("".join(c if c.isprintable() else " " for c in value).split())


def color(text, code):
    if os.environ.get("NO_COLOR"):
        return text
    return f"\033[{code}m{text}\033[0m"


def remaining(label, percent):
    percent = round(max(0, min(100, percent)))
    code = 31 if percent <= 10 else 33 if percent <= 25 else 32
    return color(f"{label} {percent}% left", code)


def status_line(data):
    parts = []
    model = data.get("model") or {}
    name = model.get("display_name") or model.get("id") or "Claude"
    effort = (data.get("effort") or {}).get("level")
    parts.append(color(clean(f"{name} {effort}" if effort else name), 36))

    cwd = (data.get("workspace") or {}).get("current_dir") or data.get("cwd")
    if cwd:
        home = os.path.expanduser("~")
        if cwd == home or cwd.startswith(home + "/"):
            cwd = "~" + cwd[len(home):]
        parts.append(color(clean(cwd), 34))

    title = clean(data.get("session_name") or "")
    if title:
        parts.append(title)

    context = (data.get("context_window") or {}).get("remaining_percentage")
    if context is not None:
        parts.append(remaining("ctx", context))

    limits = data.get("rate_limits") or {}
    for key, label in (("five_hour", "5h"), ("seven_day", "week")):
        used = (limits.get(key) or {}).get("used_percentage")
        if used is not None:
            parts.append(remaining(label, 100 - used))

    cost = (data.get("cost") or {}).get("total_cost_usd")
    if cost is not None:
        parts.append(color(f"${cost:.2f}", 35))

    return color(" · ", 2).join(parts)


if __name__ == "__main__":
    print(status_line(json.load(sys.stdin)))

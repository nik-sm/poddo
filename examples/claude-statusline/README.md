# Status line for Claude Code

Shows the model, remaining context and usage limits in every sandbox. Copy the script on the host:

```sh
cp statusline.py ~/.local/state/podly/agents/claude/
```

Then add this to `~/.local/state/podly/agents/claude/settings.json`:

```json
{ "statusLine": { "type": "command", "command": "python3 ~/.claude/statusline.py" } }
```

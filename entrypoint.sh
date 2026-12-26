#!/bin/sh
# Copy the dotfiles (mounted read-only at ~/.dotfiles) into the home folder, mark the sandbox
# ready for `podly` to attach, then run the command.
# Workers have no dotfiles.
[ ! -d "$HOME/.dotfiles" ] || cp -a "$HOME/.dotfiles/." "$HOME/"
infocmp "$TERM" >/dev/null 2>&1 || export TERM=xterm-256color

: >/tmp/podly-ready
exec "$@"

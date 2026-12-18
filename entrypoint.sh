#!/bin/sh
# Copy the dotfiles (mounted read-only at ~/.dotfiles) into the home folder, mark the sandbox
# ready for `poddo` to attach, then run the command.
cp -a "$HOME/.dotfiles/." "$HOME/"
: >/tmp/poddo-ready
exec "$@"

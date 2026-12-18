# poddo base image: Claude Code, Codex and a comfortable zsh on Debian 13.
# Projects extend it with .poddo/Containerfile
# (`ARG BASE` / `FROM $BASE`).
FROM docker.io/library/debian:trixie-slim

# Nested rootless builds may lack Debian's nogroup (65534). Keep apt downloads unprivileged.
RUN groupadd --system apt-download && usermod -g apt-download _apt

# Packages come over HTTPS, for hosts that allow nothing else. apt checks the signature of every
# package list and the hash of every package against it, so the certificate bundle can be fetched
# before HTTPS certificates can be checked; every later download checks them too.
RUN sed -i 's|http://deb.debian.org|https://deb.debian.org|' /etc/apt/sources.list.d/debian.sources \
 && apt-get -o Acquire::https::Verify-Peer=false update \
 && apt-get -o Acquire::https::Verify-Peer=false install -y --no-install-recommends ca-certificates \
 && rm -rf /var/lib/apt/lists/*

# uid/gid 1000. poddo maps the host user onto it (--userns keep-id), so files the
# agent writes in the workspace are owned by the host user, on Linux and macOS alike.
RUN groupadd --gid 1000 dev \
    && useradd --uid 1000 --gid 1000 -m -s /bin/zsh dev \
    && apt-get update \
    && apt-get install -y --no-install-recommends \
        ca-certificates curl git less locales procps psmisc file jq tree ncurses-term \
        bat eza fd-find fzf nano neovim ripgrep tmux python3 \
        zsh zsh-autosuggestions zsh-syntax-highlighting \
    && apt-get clean \
    && rm -rf /var/lib/apt/lists/*

RUN echo "en_US.UTF-8 UTF-8" > /etc/locale.gen && locale-gen
ENV LANG="en_US.UTF-8" LC_ALL="en_US.UTF-8"

# Debian renames bat to batcat and fd to fdfind
RUN ln -s /usr/bin/batcat /usr/local/bin/bat \
    && ln -s /usr/bin/fdfind /usr/local/bin/fd

COPY --chmod=755 entrypoint.sh /usr/local/bin/poddo-entrypoint

# Defaults for zsh and tmux, read before the user's own ~/.zshrc and ~/.tmux.conf.
COPY defaults/zshrc /etc/zsh/poddo.zsh
COPY defaults/tmux.conf /etc/tmux.conf
RUN echo 'source /etc/zsh/poddo.zsh' >> /etc/zsh/zshrc

USER dev
WORKDIR /home/dev

# `poddo build` changes this value, which reruns the installs below (latest versions).
ARG AGENTS_BUST=0

# Codex. CODEX_HOME points the install away from ~/.codex, which is mounted at run time.
RUN curl -fsSL https://chatgpt.com/codex/install.sh -o /tmp/install-codex.sh \
    && CODEX_HOME=/home/dev/.local/share/codex CODEX_NON_INTERACTIVE=1 sh /tmp/install-codex.sh \
    && /home/dev/.local/bin/codex --version \
    && rm /tmp/install-codex.sh

# Claude Code (native install, to ~/.local/bin)
RUN curl -fsSL https://claude.ai/install.sh -o /tmp/install-claude.sh \
    && bash /tmp/install-claude.sh \
    && /home/dev/.local/bin/claude --version \
    && rm /tmp/install-claude.sh

# Mount points, and an empty .zshrc so zsh doesn't open its new-user wizard when no
# dotfiles are set up (a .zshrc in the dotfiles folder replaces it).
RUN mkdir -p /home/dev/.claude /home/dev/.codex /home/dev/.local/state/poddo \
    && touch /home/dev/.zshrc

ENV PATH="/home/dev/.local/bin:${PATH}" \
    CLAUDE_CONFIG_DIR=/home/dev/.claude \
    CLAUDE_CODE_DISABLE_NONESSENTIAL_TRAFFIC=1 \
    DISABLE_AUTOUPDATER=1 \
    DISABLE_TELEMETRY=1 \
    DO_NOT_TRACK=1

ENTRYPOINT ["/usr/local/bin/poddo-entrypoint"]
CMD ["zsh"]

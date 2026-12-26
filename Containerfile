# podly base image: Claude Code, Codex and a comfortable zsh on Debian 13.
# Projects extend it with .podly/Containerfile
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

# uid/gid 1000. podly maps the host user onto it (--userns keep-id), so files the
# agent writes in the workspace are owned by the host user, on Linux and macOS alike.
RUN groupadd --gid 1000 dev \
    && useradd --uid 1000 --gid 1000 -m -s /bin/zsh dev \
    && apt-get update \
    && apt-get install -y --no-install-recommends \
        ca-certificates curl git less locales procps psmisc file jq tree ncurses-term \
        bat eza fd-find fzf nano ripgrep tmux python3 \
        zsh zsh-autosuggestions zsh-syntax-highlighting \
    && apt-get clean \
    && rm -rf /var/lib/apt/lists/*

RUN echo "en_US.UTF-8 UTF-8" > /etc/locale.gen && locale-gen
ENV LANG="en_US.UTF-8" LC_ALL="en_US.UTF-8"

# Debian renames bat to batcat and fd to fdfind
RUN ln -s /usr/bin/batcat /usr/local/bin/bat \
    && ln -s /usr/bin/fdfind /usr/local/bin/fd

# Debian 13's Neovim predates vim.pack. Keep the release runtime alongside the binary.
RUN set -eu; \
    case "$(dpkg --print-architecture)" in \
        amd64) arch=x86_64; sha=c5729f72f4e1928b5a986237f6b9e0751471724734389c3d6110dab857a805a0 ;; \
        arm64) arch=arm64; sha=2b7008f7f7dbf794b5d9e9a21422d629b4e46df98954b67eca1e0700c21f98b8 ;; \
        *) echo "Unsupported Neovim architecture: $(dpkg --print-architecture)" >&2; exit 1 ;; \
    esac; \
    curl -fsSL "https://github.com/neovim/neovim/releases/download/v0.13.0/nvim-linux-$arch.tar.gz" -o /tmp/nvim.tar.gz; \
    echo "$sha  /tmp/nvim.tar.gz" | sha256sum -c -; \
    mkdir -p /opt/nvim; \
    tar -xzf /tmp/nvim.tar.gz --no-same-owner --strip-components=1 -C /opt/nvim; \
    rm /tmp/nvim.tar.gz; \
    ln -s /opt/nvim/bin/nvim /usr/local/bin/nvim; \
    nvim --version

COPY --chmod=755 entrypoint.sh /usr/local/bin/podly-entrypoint

# Defaults for zsh and tmux, read before the user's own ~/.zshrc and ~/.tmux.conf.
COPY defaults/zshrc /etc/zsh/podly.zsh
COPY defaults/tmux.conf /etc/tmux.conf
RUN echo 'source /etc/zsh/podly.zsh' >> /etc/zsh/zshrc

USER dev
WORKDIR /home/dev

# `podly build` changes this value, which reruns the installs below (latest versions).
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
RUN mkdir -p /home/dev/.claude /home/dev/.codex /home/dev/.local/state/podly \
    && touch /home/dev/.zshrc

ENV PATH="/home/dev/.local/bin:${PATH}" \
    CLAUDE_CONFIG_DIR=/home/dev/.claude \
    CLAUDE_CODE_DISABLE_NONESSENTIAL_TRAFFIC=1 \
    DISABLE_AUTOUPDATER=1 \
    DISABLE_TELEMETRY=1 \
    DO_NOT_TRACK=1

ENTRYPOINT ["/usr/local/bin/podly-entrypoint"]
CMD ["zsh"]

FROM archlinux:base AS build
RUN pacman -Syu --noconfirm --needed rust gcc cmake
WORKDIR /src
COPY Cargo.toml Cargo.lock ./
# Compile the dependencies in their own layer, so that later builds are fast.
RUN mkdir src && echo 'fn main() {}' >src/main.rs && cargo build --release --locked && rm -r src
COPY src src
COPY ui ui
RUN touch src/main.rs && cargo build --release --locked && cp target/release/agent-hub /agent-hub

FROM archlinux:base
# Only the docker command line is used, not the daemon.
RUN pacman -Syu --noconfirm --needed docker && pacman -Scc --noconfirm
# For models that run with a Claude subscription. The weekly build and its tests keep it up to date.
RUN curl -fsSL https://claude.ai/install.sh | bash -s stable \
 && cp -L /root/.local/bin/claude /usr/local/bin/claude \
 && rm -rf /root/.local /root/.claude* /root/.cache \
 && claude --version
COPY --from=build /agent-hub /usr/local/bin/agent-hub
CMD ["agent-hub"]

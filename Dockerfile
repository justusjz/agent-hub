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
COPY --from=build /agent-hub /usr/local/bin/agent-hub
CMD ["agent-hub"]

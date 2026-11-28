FROM rust:1-bookworm AS build
WORKDIR /src
COPY . .
RUN --mount=type=cache,target=/usr/local/cargo/registry \
    --mount=type=cache,target=/src/target \
    cargo build --release -p ftsync-server --locked \
 && cp target/release/ftsync-server /ftsync-server && mkdir /data

FROM gcr.io/distroless/cc-debian12:nonroot
COPY --from=build /ftsync-server /usr/local/bin/ftsync-server
COPY --from=build --chown=nonroot:nonroot /data /data
VOLUME /data
EXPOSE 8080
USER nonroot
ENTRYPOINT ["/usr/local/bin/ftsync-server"]

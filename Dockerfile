ARG RUST_IMAGE=rust:1.91.1-bookworm
ARG RUNTIME_IMAGE=debian:bookworm-slim
FROM ${RUST_IMAGE} AS build
WORKDIR /build
COPY Cargo.toml Cargo.lock ./
COPY src ./src
RUN cargo build --release --locked --offline --bin branchmortar

FROM ${RUNTIME_IMAGE}
RUN mkdir -p /var/lib/branchmortar /run/branchmortar && chown 65532:65532 /var/lib/branchmortar /run/branchmortar
COPY --from=build /build/target/release/branchmortar /usr/local/bin/branchmortar
USER 65532:65532
ENTRYPOINT ["branchmortar"]
CMD ["serve", "--data", "/var/lib/branchmortar", "--socket", "/run/branchmortar/store.sock"]

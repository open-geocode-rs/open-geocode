# open-geocode server image. The Pack is mounted, not baked in.
# The server reads a place table kept beside the Pack, as the Pack file name with .places added,
# and builds it on open when it is missing, which fails on a read-only mount.
# Build it once where the folder is writable, then mount the folder that holds both files.
#   open-geocode pack places --pack /srv/packs/new-zealand.ogp
#   docker run -p 8080:8080 -v /srv/packs:/packs:ro ghcr.io/open-geocode-rs/open-geocode \
#     serve --pack /packs/new-zealand.ogp --bind 0.0.0.0:8080
#
# glibc, not static musl: on the Netherlands Pack musl's memcpy cut /geocode throughput by a third
# and raised p99 under load sixfold. Builder and runtime are both Debian 13, so glibc versions match.

FROM rust:1.100.1-slim-trixie@sha256:ad7ede69a91f2774ba938f9beeb7971568f056854f269b7be7b27cfb4d72062e AS chef
RUN cargo install cargo-chef --locked --version 0.1.78 \
 && cargo install cargo-about --locked --features cli --version 0.9.3
WORKDIR /src
# The pinned compiler builds og, whichever Rust the base image carries.
COPY rust-toolchain.toml .
RUN rustup toolchain install

FROM chef AS planner
COPY . .
RUN cargo chef prepare --recipe-path recipe.json

# Dependencies compile in their own layer, keyed on the lockfile, so a source change rebuilds og alone.
FROM chef AS build
COPY --from=planner /src/recipe.json recipe.json
RUN cargo chef cook --profile dist --locked --bin open-geocode --recipe-path recipe.json
COPY . .
RUN cargo build --profile dist --locked --bin open-geocode
# The image ships open-geocode alone, so the og interface's crates are left out.
RUN cargo about generate --locked --fail -o THIRD-PARTY-LICENSES about.hbs

# Distroless cc: glibc, libgcc and CA certificates only. No shell, no package manager, uid 65532.
FROM gcr.io/distroless/cc-debian13:nonroot@sha256:08476c244888bfb425bae1ae4dd7c17f093e972aab8426883d97f3c6f280f7c1
COPY --from=build /src/target/dist/open-geocode /usr/local/bin/open-geocode
COPY --from=build /src/LICENSE /src/NOTICE /src/THIRD-PARTY-LICENSES /usr/share/doc/open-geocode/
EXPOSE 8080
HEALTHCHECK --interval=30s --timeout=5s --start-period=30s CMD ["open-geocode", "health"]
ENTRYPOINT ["open-geocode"]
CMD ["serve", "--pack", "/packs/pack", "--bind", "0.0.0.0:8080"]

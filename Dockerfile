FROM rust:1.97-bookworm AS build
WORKDIR /src
COPY . .
RUN cargo build --locked --release -p pgarbor-cli -p pgarbor-ffi

FROM ubuntu:24.04
LABEL org.opencontainers.image.source="https://github.com/alliecatowo/pgarbor" \
      org.opencontainers.image.licenses="PolyForm-Small-Business-1.0.0"
COPY --from=build /src/target/release/pgarbor /usr/local/bin/
COPY --from=build /src/target/release/libpgarbor_ffi.so /usr/local/lib/
COPY LICENSE* LICENSING.md THIRD_PARTY_NOTICES.md /usr/share/doc/pgarbor/
COPY packaging/entrypoint.sh /usr/local/bin/pgarbor-entrypoint
RUN install -d -m 0700 -o 10001 -g 10001 /data && ldconfig
USER 10001:10001
WORKDIR /data
VOLUME /data
EXPOSE 5432
HEALTHCHECK --interval=10s --timeout=3s CMD bash -c 'exec 3<>/dev/tcp/127.0.0.1/5432'
ENTRYPOINT ["pgarbor-entrypoint"]
CMD ["serve"]

# syntax=docker/dockerfile:1
# PGArbor v0.1.0-pre-alpha.4 ships a linux/amd64 CLI.
FROM ghcr.io/alliecatowo/pgarbor@sha256:12bde1497b3b9c1a811dab5e86e574b855d52554c79a1cb2729617593fccb64b AS engine
FROM node:24.22.2-bookworm-slim@sha256:01d566e8d94d8c619591d78652babfccd3c6992a3dffa9ed5ab39e11cf6c70e9 AS node
FROM node AS deps
WORKDIR /app
COPY package.json pnpm-lock.yaml pnpm-workspace.yaml ./
COPY worker/package.json worker/
RUN npm install -g "$(node -p 'require("./package.json").packageManager')" --ignore-scripts && \
    pnpm --filter @pgarbor/project-worker deploy --prod --frozen-lockfile --ignore-scripts /runtime

FROM node
LABEL org.opencontainers.image.source="https://github.com/alliecatowo/pgarbor" \
      org.opencontainers.image.licenses="PolyForm-Small-Business-1.0.0"
WORKDIR /app
COPY --from=engine /usr/local/bin/pgarbor /usr/local/bin/pgarbor
COPY --from=engine /usr/share/doc/pgarbor/ /usr/share/doc/pgarbor/
COPY --from=deps /runtime/ ./worker/
COPY package.json ./
COPY worker/*.mjs worker/
COPY lib/projects.ts lib/fixture-policy.ts lib/
COPY LICENSE ./
ENV NODE_ENV=production PGARBOR_BIN=/usr/local/bin/pgarbor
USER node
RUN pgarbor --version && node --input-type=module -e "import './worker/provision.mjs'"
ENTRYPOINT ["node", "worker/start.mjs"]
CMD ["start"]

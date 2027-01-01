# The plan of Railpack's examples/node-npm (4d49a9f), step by step.
FROM ghcr.io/railwayapp/railpack-builder:mise-2026.12.19 AS mise
WORKDIR /app
ENV MISE_CACHE_DIR=/mise/cache MISE_CONFIG_DIR=/mise MISE_DATA_DIR=/mise \
    MISE_INSTALLS_DIR=/mise/installs MISE_SHIMS_DIR=/mise/shims
ENV PATH=/mise/shims:$PATH
COPY <<TOML /etc/mise/config.toml
[tools]
  [tools.node]
    version = "23.5.0"
TOML
RUN ["mise", "install"]

FROM mise AS install
ENV CI=true NODE_ENV=production NPM_CONFIG_FETCH_RETRIES=5 NPM_CONFIG_FUND=false \
    NPM_CONFIG_PRODUCTION=false NPM_CONFIG_UPDATE_NOTIFIER=false
ENV PATH=/app/node_modules/.bin:$PATH
COPY package-lock.json package-lock.json
COPY package.json package.json
RUN --mount=type=cache,id=npm-install,target=/root/.npm ["sh", "-c", "npm ci"]

FROM install AS build
COPY . /app

FROM ghcr.io/railwayapp/railpack-runtime:mise-2026.12.19 AS runtime
RUN --mount=type=cache,id=apt,target=/var/cache/apt,sharing=locked \
    --mount=type=cache,id=apt-lists,target=/var/lib/apt/lists,sharing=locked \
    ["sh", "-c", "apt-get update && apt-get install -y libatomic1"]

FROM runtime
COPY --from=mise /mise/shims /mise/shims
COPY --from=mise /mise/installs /mise/installs
COPY --from=mise /usr/local/bin/mise /usr/local/bin/mise
COPY --from=mise /etc/mise/config.toml /etc/mise/config.toml
COPY --from=mise /root/.local/state/mise /root/.local/state/mise
COPY --from=build /app/node_modules /app/node_modules
COPY --from=build --exclude=node_modules --exclude=.yarn /root/.cache /root/.cache
COPY --from=build --exclude=node_modules --exclude=.yarn /app /app
WORKDIR /app
ENV CI=true NODE_ENV=production NPM_CONFIG_FETCH_RETRIES=5 NPM_CONFIG_FUND=false \
    NPM_CONFIG_PRODUCTION=false NPM_CONFIG_UPDATE_NOTIFIER=false RAILPACK_VERSION=dev \
    PATH=/app/node_modules/.bin:/mise/shims:/usr/local/sbin:/usr/local/bin:/usr/sbin:/usr/bin:/sbin:/bin
ENTRYPOINT ["/bin/bash", "-c"]
CMD ["npm run start"]

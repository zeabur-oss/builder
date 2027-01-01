# The plan of Railpack's examples/python-pip (4d49a9f), step by step.
FROM ghcr.io/railwayapp/railpack-builder:mise-2026.12.19 AS mise
WORKDIR /app
ENV MISE_CACHE_DIR=/mise/cache MISE_CONFIG_DIR=/mise MISE_DATA_DIR=/mise \
    MISE_INSTALLS_DIR=/mise/installs MISE_SHIMS_DIR=/mise/shims
ENV PATH=/mise/shims:$PATH
COPY .python-version .python-version
COPY <<TOML /etc/mise/config.toml
[tools]
  [tools.python]
    version = "3.11.11"
TOML
RUN ["mise", "install"]

FROM mise AS install
ENV PIP_CACHE_DIR=/opt/pip-cache PIP_DEFAULT_TIMEOUT=100 PIP_DISABLE_PIP_VERSION_CHECK=1 \
    PYTHONDONTWRITEBYTECODE=1 PYTHONFAULTHANDLER=1 PYTHONHASHSEED=random PYTHONUNBUFFERED=1 \
    VIRTUAL_ENV=/app/.venv
RUN --mount=type=cache,id=pip,target=/opt/pip-cache ["python", "-m", "venv", "/app/.venv"]
ENV PATH=/app/.venv/bin:$PATH
COPY requirements.txt requirements.txt
RUN --mount=type=cache,id=pip,target=/opt/pip-cache ["pip", "install", "-r", "requirements.txt"]

FROM install AS build
COPY . /app

FROM ghcr.io/railwayapp/railpack-runtime:mise-2026.12.19
COPY --from=mise /mise/shims /mise/shims
COPY --from=mise /mise/installs /mise/installs
COPY --from=mise /usr/local/bin/mise /usr/local/bin/mise
COPY --from=mise /etc/mise/config.toml /etc/mise/config.toml
COPY --from=mise /root/.local/state/mise /root/.local/state/mise
COPY --from=build /app/.venv /app/.venv
COPY --from=build --exclude=.venv /app /app
WORKDIR /app
ENV PIP_DEFAULT_TIMEOUT=100 PIP_DISABLE_PIP_VERSION_CHECK=1 PYTHONDONTWRITEBYTECODE=1 \
    PYTHONFAULTHANDLER=1 PYTHONHASHSEED=random PYTHONUNBUFFERED=1 RAILPACK_VERSION=dev \
    PATH=/app/.venv/bin:/mise/shims:/usr/local/sbin:/usr/local/bin:/usr/sbin:/usr/bin:/sbin:/bin
ENTRYPOINT ["/bin/bash", "-c"]
CMD ["python app.py"]

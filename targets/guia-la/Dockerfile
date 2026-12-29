# Warm image for luandro/guia-la (walking skeleton; M2-05 owns the real recipe).
# Build it from a guia-la checkout at the base commit, on the factory host:
#   docker build -t factory/guia-la:warm -f <factory-runtime>/targets/guia-la/Dockerfile <guia-la checkout>
# It holds Node 24, pnpm and a pnpm store filled by `pnpm fetch` (which reads only the
# lockfile and runs no repository code), so the sandbox can install offline.
# CI builds it and runs the offline install and the suite in the sandbox's setup
# (targets/guia-la/check.sh). Rebuild it when pnpm-lock.yaml or
# the pnpm version in package.json changes.
FROM node:24-slim
ENV COREPACK_HOME=/opt/corepack \
    COREPACK_ENABLE_DOWNLOAD_PROMPT=0 \
    PNPM_STORE=/opt/pnpm-store \
    XDG_CACHE_HOME=/opt/cache
# ripgrep is for OpenCode: its search tools run `rg`, and without one they try to download it,
# which the sandbox's missing network turns into an error on every search.
# Some guia-la tests run git, jq and python3 (for example tools/ci-security,
# tools/native-trigger and scripts/check.test.ts), and the gate needs the whole suite to pass in the sandbox.
# ca-certificates is for Wrangler, which some guia-la tests start (tools/launch): its runtime
# does not start without any, even when nothing goes over the network.
# procps is for `ps`, with which guia-la's story server and its tests (tools/story-server)
# find the processes they started, to stop them.
# The tree at /work belongs to the factory user and the tests run as the worker, so git
# would refuse it as owned by someone else; safe.directory trusts /work and nothing else.
RUN apt-get update && apt-get install -y --no-install-recommends ca-certificates git jq procps python3 ripgrep \
    && rm -rf /var/lib/apt/lists/* \
    && git config --system --add safe.directory /work
# The pnpm version guia-la pins. With another one, pnpm would try to download the pinned
# version, which the sandbox's missing network makes impossible.
COPY package.json /opt/target/package.json
RUN corepack enable \
    && corepack prepare "$(node -p "require('/opt/target/package.json').packageManager")" --activate \
    && chmod -R a+rX /opt/corepack
WORKDIR /seed
COPY pnpm-lock.yaml pnpm-workspace.yaml ./
# The sandbox's root is read-only, so the store must be readable without writing. pnpm
# keeps its index in SQLite in WAL mode, which needs a writable directory even to read;
# the rollback journal does not. The metadata cache in /opt/cache lets pnpm check the
# lockfile against its supply-chain policy offline.
RUN pnpm fetch --store-dir "$PNPM_STORE" \
    && node -e "new (require('node:sqlite').DatabaseSync)('$PNPM_STORE/v11/index.db').exec('PRAGMA journal_mode=DELETE')" \
    && chmod -R a+rX "$PNPM_STORE" /opt/cache && rm -rf /seed
# The worker's checkout has no .git, so rg does not honour guia-la's .gitignore and would
# search every dependency; one long minified line fails OpenCode's whole search. rg reads
# .ignore files from parent directories without Git, and /work stays as it is.
RUN echo 'node_modules/' > /.ignore
WORKDIR /work

# Run with Docker

The image is `ghcr.io/reyemtech/axle`, multi-arch (amd64 and arm64), built on distroless and
running as a non-root user (uid 65532). Its entrypoint is `axl` and its default command is
`serve --bind 0.0.0.0:7420`. SQLite data goes in the `/data` volume. The image's `axl` is the
thin client; `serve`, `migrate` and `token` run in the full binary beside it, `axl-server`,
which `axl` replaces itself with ([Server commands and
`axl-server`](../cli.md#server-commands-and-axl-server)), so every command on this page works
as written.

Tags: `latest` and the release version (for example `0.1.0`).

**Upgrading from 0.2.** Since 0.3.0 the image's `axl` is the thin client and the server is
`axl-server`. The default command, `kubectl exec … axl token create` and the other documented
commands work unchanged. A script that copies `/usr/local/bin/axl` out of the image to run a
server elsewhere copies `/usr/local/bin/axl-server` instead. A database migrated by 0.2.16 or
later can't be served by an older release again (its rebuild migrations), so roll back by
restoring a backup, not by pinning an older tag.

How many agents one server carries, per database, and what to tune: [supported
scale](../configuration.md#supported-scale).

## SQLite

```sh
docker run -d --name axle \
  -p 127.0.0.1:7420:7420 \
  -v axle-data:/data \
  -e DATABASE_URL=sqlite:///data/axl.db \
  -e AXL_ADMIN_SECRET="$(openssl rand -hex 16)" \
  ghcr.io/reyemtech/axle:latest
```

Inside the container the server binds `0.0.0.0`, so it refuses to start until you choose a
UI sign-in. The example uses a secret; read it back with
`docker inspect axle --format '{{range .Config.Env}}{{println .}}{{end}}' | grep AXL_ADMIN_SECRET`,
or set your own value. The other choices:

- `-e AXL_TRUSTED_HEADER=X-Auth-Request-Email` behind an authenticating proxy that sets and
  strips that header.
- `-e AXL_UI_AUTH=none` when the port is reachable only from your machine or a VPN. Add
  `-e AXL_ALLOWED_HOSTS=<name>` for any host name you browse to other than `localhost`.

The `-p 127.0.0.1:…` mapping publishes the port on loopback only. Widen it only behind TLS.

Machines connect from **Tokens → Connect a machine** in the web UI (set `AXL_PUBLIC_URL`;
see [below](#letting-machines-connect)). To create a token by hand instead, run this inside
the container:

```sh
docker exec axle axl token create --label laptop
```

The token is printed once. Put it in `~/.axl/token` (mode 0600) on the machine that runs the
harness, never in a prompt or a committed file.

## Postgres

```sh
docker run -d --name axle \
  -p 127.0.0.1:7420:7420 \
  -e DATABASE_URL=postgres://axle:password@db.example.com:5432/axle \
  -e AXL_ADMIN_SECRET="$(openssl rand -hex 16)" \
  ghcr.io/reyemtech/axle:latest
```

No volume is needed; the schema is migrated on start.

### Moving an existing server here

To bring the data of a server you already run (say, the local SQLite one from `axl install`)
into this deployment, start it with an empty database, then run on the old server's machine:

```sh
axl move --from local --to https://axle.example.com
```

It checks both run the same version, copies every record in one transaction, verifies the
counts and offers to point the machine at the new server. The old server is left untouched
as a rollback. See [moving to another server](../cli.md#moving-to-another-server).

### Backups

The image has no shell or `sqlite3`: back up the `axle-data` volume from a throwaway
container, and Postgres with `pg_dump` as a superuser. See
[back up and restore](backup.md#docker).

## Compose

```yaml
services:
  axle:
    image: ghcr.io/reyemtech/axle:latest
    restart: unless-stopped
    ports:
      - "127.0.0.1:7420:7420"
    environment:
      DATABASE_URL: sqlite:///data/axl.db
      AXL_ADMIN_SECRET: ${AXL_ADMIN_SECRET:?set AXL_ADMIN_SECRET (16+ characters)}
    volumes:
      - axle-data:/data
volumes:
  axle-data:
```

```sh
export AXL_ADMIN_SECRET="$(openssl rand -hex 16)"
docker compose up -d
docker compose exec axle axl token create --label laptop
```

## Letting machines connect

Set `AXL_PUBLIC_URL` to the address people will use, so **Tokens → Connect a machine** and
`/install.sh` can hand it out. Add one line to either `docker run` above (or to the `environment:` of your compose file):

```sh
  -e AXL_PUBLIC_URL=https://axle.example.com \
```

Behind a reverse proxy also set `AXL_TRUSTED_PROXY_HEADER` (for example `X-Forwarded-For`)
so the enrollment limit counts clients, not the proxy; see
[security](../security.md#enrollment).

## Metrics

Set `AXL_METRICS_BIND` to open the Prometheus listener on a second port, and publish that
port only where your scraper can reach it. It answers only `GET /metrics` and has no
sign-in, so never route it through the reverse proxy. Add to the `docker run`:

```sh
  -e AXL_METRICS_BIND=0.0.0.0:9420 \
  -p 127.0.0.1:9420:9420 \
```

`127.0.0.1:` keeps it on the host's loopback; with Prometheus in another container on the
same Docker network, skip `-p` and scrape `axle:9420`. See
[Configuration: Metrics](../configuration.md#metrics) for the metric names and example queries.

## Behind a reverse proxy

Terminate TLS in the proxy and set `AXL_COOKIE_SECURE=true`. The UI and `/v1/events` use
server-sent events, so turn off response buffering and allow idle connections of at least
an hour. For nginx:

```nginx
location / {
    proxy_pass http://127.0.0.1:7420;
    proxy_set_header Host $host;
    proxy_buffering off;
    proxy_read_timeout 3600s;
    proxy_send_timeout 3600s;
}
```

## Build the image yourself

```sh
docker build -t axle .
```

`tests/smoke.sh` builds the image and checks it end to end.

## Amazon ECR

Releases can also be mirrored to Amazon ECR when the maintainers enable it; see
[releasing](../releasing.md).

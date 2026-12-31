---
title: Serve the API
description: Run the OpenGeocode HTTP API from a pack, choose the bind address, check health and readiness, and deploy it on a VM or a scale-to-zero platform.
---

Start the API with the name of a pack in your og home directory, or pass a path to a pack on disk.

```sh
og serve canada-ontario
```

When the server starts, it prints the pack path and the address it's listening on.
By default, the API is at [http://127.0.0.1:8080](http://127.0.0.1:8080) and accepts connections from this machine only.

## `--bind`

To listen on another address or port, use `--bind`.

```sh
og serve canada-ontario --bind 0.0.0.0:8080
```

## `--cors-origin`

A browser keeps og's answers from a web page served from another origin, such as `https://app.example.com` calling `https://geo.example.com`.
To let a page call og directly, name its origin.

```sh
og serve canada-ontario --cors-origin https://app.example.com
```

Repeat it for more origins, or pass `*` to allow any.
You don't need it when a proxy serves the page and og from one origin, or when your backend calls og.

## Endpoints

og serves `/geocode`, `/places`, `/autocomplete` and `/reverse` for geocoding, `/jobs` for CSV files, `/healthz` and `/readyz` for health, `/version` for the build and pack it is serving, and `/openapi.json` for its contract.
See the [API reference](/docs/api/) for every endpoint and parameter.

Single lookups are GET, and each answer carries an `ETag`.
A browser or CDN that already holds the answer sends the tag back, and og replies `304` without searching again.
The tag changes when you update og or the pack, so nobody keeps an old answer.
`/geocode`, `/places` and `/reverse` also take a batch of up to 1,000 lookups as a JSON array, sent as `QUERY` or `POST`.
Responses are compressed with zstd or gzip when the client's `Accept-Encoding` allows it.

## Health checks

Use `/healthz` as a load balancer's liveness check and `/readyz` as its readiness check.
The server opens the pack before it starts listening, so during startup a probe may fail to connect or have its connection reset.
Once the server is listening with the pack open, `/readyz` returns HTTP `200`.
Both endpoints return an empty body.

## Deploying

To deploy og, copy the binary and the pack.
There is no database to provision or migrate.

The server memory-maps the pack at startup. The operating system loads its pages as the server reads them.
The server can start on demand on platforms such as Cloud Run or Fly Machines.

To update, build a new pack, swap the file and restart.
On `SIGTERM`, og gives in-flight requests time to finish and closes any that are still open when the shutdown timeout expires.

## Docker

An image for `linux/amd64` and `linux/arm64` is published to the GitHub Container Registry, tagged `latest` and `sha-<commit>`, whenever CI passes on `main`.
Mount a pack at `/packs/pack`.

```sh
docker run -p 8080:8080 -v ~/.local/share/open-geocode/packs/canada-ontario:/packs/pack:ro ghcr.io/open-geocode-rs/open-geocode
```

The image's health check runs `open-geocode health`, which asks `/readyz`.
Kubernetes can probe `/readyz` directly.

CSV job results from `/jobs` go under `/tmp` in the container.
Mount a volume there to keep them across restarts.
With `--read-only`, mount a tmpfs at `/tmp`.

### Build a pack with Docker

The image uses `open-geocode` as its entrypoint, so it can also build a pack from a local `.osm.pbf` file.
Mount a writable output directory. On Linux, run as your own user so the container can write to it.

```sh
mkdir -p packs
docker run --rm --user "$(id -u):$(id -g)" \
  -v "$PWD/monaco.osm.pbf:/data/monaco.osm.pbf:ro" \
  -v "$PWD/packs:/packs" \
  ghcr.io/open-geocode-rs/open-geocode \
  pack build --input /data/monaco.osm.pbf --pack /packs/monaco
```

:::tip[Performance]
On the Netherlands benchmark, og served every address in the country at 100 requests a second within 1 GiB of memory, page cache included.
The two open-source geocoders in the [benchmark](/docs/benchmarks/) needed 4 GiB and 8 GiB for the same load.
:::

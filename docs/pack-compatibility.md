---
title: Pack compatibility
description: Which OpenGeocode versions read which pack schema, what to do when you upgrade, and how to check what a server is running.
---

Each pack records the schema version it was built with.
Each og version reads exactly one pack schema.

| og version | Reads pack schema |
| --- | --- |
| 1.2.0 | 13 |
| 1.1.0 and 1.1.1 | 12 |

## Upgrade og

When you upgrade to a version that reads a newer schema, rebuild your packs with that version before you switch the server over.
og refuses to open a pack built for an older schema and tells you to rebuild it or [download a current pack](/docs/guides/download-packs/).

## Packs newer than og

A pack built by a newer og may use a schema your og cannot read.
og refuses to open it and tells you to update og.

## Check what a server runs

[`GET /version`](/docs/api/operations/version/) returns the server version, the pack's content ID and schema version, and the og version and build time recorded in the pack.

```sh
curl http://127.0.0.1:8080/version
```

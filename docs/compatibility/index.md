---
title: Compatibility
description: Use Google, Mapbox, HERE or Precisely request and response formats with a self-hosted OpenGeocode server.
---

Keep the geocoding API your app already uses.
Point supported requests at OpenGeocode, and it answers in the vendor's format from your own pack.

## Compare adapters

Each vendor's guide gives the endpoint to change and what OpenGeocode leaves out.

| Adapter | Forward and reverse | Suggestions and lookup | Place search | Batch geocoding |
| --- | --- | --- | --- | --- |
| [Google](/docs/compatibility/google/) | Geocoding v4 | Places (New) v1 | Text and Nearby Search | Unavailable |
| [Mapbox](/docs/compatibility/mapbox/) | Geocoding v6 | Search Box v1 | Search Box forward and category search | Geocoding v6, one request |
| [HERE](/docs/compatibility/here/) | Geocoding and Search v7 | Autosuggest and Lookup | Discover and Browse | Batch v7, file jobs |
| [Precisely](/docs/compatibility/precisely/) | Geo Addressing v1 | Autocomplete and address lookup | Unavailable | Bulk Geo Addressing v2, file jobs |

## Change the endpoint

- **Direct HTTP.** Replace the vendor host with your server URL followed by the vendor prefix from its guide.
  Keep the method, the versioned path and the request payload.
  Use your gateway's authentication in place of vendor credentials.
- **OpenGeocode SDK.** Import the vendor client and set `baseUrl` to your server URL.
  The client adds the vendor prefix.
  A client given only vendor credentials calls the vendor itself.
- **Existing vendor SDK.** Keep it if you can point it at OpenGeocode.
  If you can't, use the HTTP example or the OpenGeocode SDK from the vendor guide.

The guides' examples run on the [USA pack](/docs/guides/download-packs/).
If your app reads OpenGeocode's own GeoJSON, use the [native TypeScript client](/docs/guides/typescript/).

## Move lookup IDs with your traffic

OpenGeocode issues its own IDs, so keep search, suggestions and the follow-up lookup on the same backend.
To move records keyed by a vendor ID, search again with the address or coordinates you have and store the new ID.
Before you switch traffic, replay the requests your app depends on against the pack you will serve.

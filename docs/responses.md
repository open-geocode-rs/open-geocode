---
title: Responses
description: Native forward and reverse lookups return GeoJSON FeatureCollections. This page explains the feature properties, layers, accuracy tiers, score and confidence, and the RFC 9457 error format.
---

The native forward and reverse endpoints return GeoJSON `FeatureCollection` objects.
Forward results include a ranking score.
Reverse results include the distance from the query point in metres.

Look up the Empire State Building on the [USA pack](/docs/guides/download-packs/).

```sh
curl --get 'http://127.0.0.1:8080/geocode' \
  --data-urlencode 'q=350 Fifth Avenue, New York, NY 10118' \
  --data 'layer=address' --data 'limit=1'
```

```json
{
  "type": "FeatureCollection",
  "geocoding": {
    "version": "1",
    "query": "350 Fifth Avenue, New York, NY 10118",
    "attribution": [
      {
        "text": "© OpenStreetMap contributors",
        "licence": "ODbL 1.0",
        "url": "https://www.openstreetmap.org/copyright"
      },
      {
        "text": "Timezone boundaries © OpenStreetMap contributors",
        "licence": "ODbL 1.0",
        "url": "https://github.com/evansiroky/timezone-boundary-builder"
      }
    ]
  },
  "features": [
    {
      "type": "Feature",
      "geometry": {
        "type": "Point",
        "coordinates": [
          -73.9850334,
          40.7484288
        ]
      },
      "properties": {
        "id": "osm:node:883234965",
        "layer": "address",
        "accuracy": "rooftop",
        "name": "350 5th Avenue",
        "label": "350 5th Avenue, New York, NY, 10118",
        "timezone": "America/New_York",
        "address_lines": [
          "350 5th Avenue",
          "New York, NY 10118",
          "United States"
        ],
        "address": {
          "housenumber": "350",
          "street": "5th Avenue",
          "locality": "New York",
          "region": "NY",
          "postcode": "10118",
          "street_parts": {
            "name": "5th",
            "type": "Avenue"
          }
        },
        "context": {
          "neighbourhood": {
            "id": "osm:relation:7340060",
            "name": "Manhattan Community Board 5"
          },
          "sublocality": {
            "id": "osm:relation:8398124",
            "name": "Manhattan"
          },
          "locality": {
            "id": "osm:relation:175905",
            "name": "New York"
          },
          "region": {
            "id": "osm:relation:61320",
            "name": "New York",
            "code": "US-NY"
          },
          "country": {
            "id": "derived:country:US",
            "name": "United States",
            "code": "US"
          },
          "place": {
            "id": "osm:relation:3954665",
            "name": "Manhattan Island"
          }
        },
        "source": {
          "dataset": "osm"
        },
        "score": 0.0,
        "match": {
          "housenumber": "matched",
          "street": "matched",
          "locality": "matched",
          "region": "matched",
          "postcode": "matched"
        }
      }
    }
  ]
}
```

Coordinates are `[longitude, latitude]`, as GeoJSON requires.

## Layers

`layer` is the kind of record a feature is, one of `address`, `street`, `interpolation`, `postcode`, `poi`, `place`, `neighbourhood`, `locality`, `district`, `region` or `country`.
Pass `layer=` to `/geocode`, `/autocomplete` or `/reverse` to get only one kind.

## Accuracy

`accuracy` says how the point relates to the thing it names, from most to least precise.

| accuracy | The point is |
| --- | --- |
| `rooftop` | the point of an address or POI |
| `interpolated` | a house number placed along a range or between its neighbours |
| `street` | a point on a street or address-range line |
| `centroid` | the centre of a mapped way or relation |
| `approximate` | a point standing for something larger, such as a town or a postcode |

## Areas

`context` names the areas around a result in up to nine fields, from the largest to the smallest: `country`, `region`, `subregion`, `district`, `subdistrict`, `locality`, `sublocality`, `neighbourhood` and `subneighbourhood`.
A field is absent where the map has no area of that kind.

`context.locality` is the town of the result, and its `source` says how og chose it.

| source | The town is |
| --- | --- |
| `address` | the one the result's own address states |
| `nearby_addresses` | the one the addresses in the same areas state |
| `map` | the city or settlement OpenStreetMap links those areas to |
| `fallback` | the one the admin levels and town points of the map give, when nothing above chooses |

`hierarchy` lists every area that covers the result's point, largest first, each with its `id`, `name`, `code` and OpenStreetMap `admin_level` where it has them.
`tiers` names the `context` fields the area fills.
An area that fills no field is listed without `tiers`, so nothing is lost when a country has more levels than `context` has fields.
An area with the `source` `point` is near the result and is not known to cover it, such as a town that is mapped only as a point.

For 8 Avenue Parmentier in Paris, `hierarchy` reads France (`country`), France métropolitaine (no tier), Île-de-France (`region`), Paris (`district`), Paris (`subdistrict`), Paris (`locality`), Paris 11e Arrondissement (`sublocality`) and Quartier de la Roquette (`neighbourhood`).

`/geocode`, `/reverse` and `/places` list `hierarchy` unless you pass `hierarchy=false`.
`/autocomplete` lists it only with `hierarchy=true`.

## Languages

`lang` takes one or more language codes, separated by commas, on `/geocode`, `/autocomplete`, `/places` and `/reverse`.

- The first code names the result, its street and the areas around it.
  A name the pack does not have in that language stays local.
- Each other code goes into `translations`, where a name in it exists.

A house takes the translated name of its own street, so `name`, `label`, `address_lines` and `address.street` all change together.

```sh
curl --get 'http://127.0.0.1:8080/geocode' \
  --data-urlencode 'q=Almirante Cadarso 26, 46005 Valencia' \
  --data 'layer=address' --data 'limit=1' --data 'lang=es'
```

On a pack of Valencia, `name` is `26 Calle del Almirante Cadarso`.
Without `lang` it is `26 Carrer de l'Almirall Cadarso`, and `lang=es,ca` returns that name in `translations` under `ca`.

Street names come from the `name:<lang>` tags of OpenStreetMap.
A pack built before og stored them still opens, and its streets keep their local names until you rebuild it.

## Kinds of place and chains

While someone types, `/autocomplete` lists only addresses and places called what is typed.
A search that lists many places at once comes beside them in `searches`, so it never takes the row of an address.
Show each as a row to pick, and send the `text` of the picked one to `/places` as `q`, with the same `focus`.

`type` says what the search lists:

- `chain` lists the branches of a chain, such as `Tim Hortons`, nearest first around `focus`.
  It comes first, and only when there is a `focus` or a `bbox` that reaches at most 50 km from its middle, a branch is among the `features`, and at least two branches are within 50 km.
  A branch is a place with that brand in the map data, or one with the same name and category.
- `category` lists a kind of place, such as `pharmacy`, `vegan restaurant` or `restaurant leiden`, nearest first around `focus`.
  A place that has the typed words as its name comes before them when it is near or well known there.
  There is one, or up to two when the words are in none of og's lists and it has to guess.
  og leaves out a kind that has no place within 50 km of `focus`, or of the town the text names.

og leaves out `searches` when there is none to offer.
`/places` returns at most 50 places, so move `focus` with the map to list branches further away.

```json
{
  "searches": [
    { "type": "chain", "text": "Pharmasave" },
    { "type": "category", "text": "pharmacy" }
  ]
}
```

## Score and confidence

- `score` ranks results within one response, highest first.
  It is not a probability, and it can't be compared across queries or packs.
  To judge a single result, use `confidence`, or `accuracy` and `layer`.
- `confidence` is the probability, from 0 to 1, that the result is the address the query asks for.
  Of results at 0.8, about 8 in 10 are correct.
  It is only present on a pack calibrated with `open-geocode geocode calibrate`, which fits it to held-out address points.
- `fallback` is `true` when nothing matched and the result is the most precise area the query names instead, such as its postcode or town.
  Its `confidence` is 0.

## Errors

Errors are [RFC 9457](https://www.rfc-editor.org/rfc/rfc9457) problem documents, served as `application/problem+json`.
Branch on `error_code`, which is one of a fixed set.
`title` and `detail` are prose and may be reworded.

| error_code | Status | Meaning | What to do |
| --- | --- | --- | --- |
| `invalid_query` | 400 | The query is missing, empty or can't be searched. | Fix the query. `detail` says what is wrong. |
| `invalid_coordinate` | 400 | A longitude or latitude is out of range. | Fix the coordinate named in `invalid_params`. |
| `limit_too_large` | 400 | `limit` is above the maximum. | Lower `limit`. |
| `malformed_parameter` | 400 | A parameter couldn't be parsed, or two parameters can't be used together. | Fix the parameter named in `detail` or `invalid_params`. |
| `malformed_body` | 400 | A batch body isn't valid JSON, or isn't an array of lookups. | Fix the body. `detail` says what is wrong. |
| `not_found` | 404 | No such endpoint, or no job with that id. A job's results expire. | Check the path or the job id. |
| `method_not_allowed` | 405 | The endpoint doesn't take this HTTP method. | Use a method listed in the `Allow` header. |
| `too_many_items` | 413 | A batch has more than 1,000 lookups. | Split the batch. |
| `body_too_large` | 413 | The request body is over the size limit. | Send a smaller body. |
| `unsupported_media_type` | 415 | The body was sent with the wrong `Content-Type`. | Send the type `detail` names. |
| `busy` | 503 | The server is answering as many requests as it can. | Retry after the seconds in the `Retry-After` header. |
| `timeout` | 503 | The lookup took longer than the server allows. | Retry. If it keeps failing, report it with `request_id`. |
| `pack_outdated` | 501 | The pack was built before this feature, such as looking places up by id. | Rebuild the pack with the current og. |
| `internal_error` | 500 | Something failed on the server. | Report it with `request_id`. |

The full schemas are in the [API reference](/docs/api/) and in [`/openapi.json`](/openapi.json).

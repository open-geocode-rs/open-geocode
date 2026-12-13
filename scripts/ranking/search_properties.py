"""Check search invariants against a running planet Pack with the 2026-12-08 data."""

import argparse
import json
import sys
import urllib.parse
import urllib.request


def cases():
    for stem, state, code in [
        ("VIA GIOSUE' CARDUCCI 97, Castenedolo", "Trentino-Alto Adige/Südtirol", ""),
        ("Unit 0001, Morlanwelz", "Liège", ""),
        ("RUA CANARIO, 34, Foz do Iguaçu", "Rio Grande do Sul", "RS"),
        ("st, Næstved Kommune", "Region Nordjylland", ""),
        ("st, Hillerød Kommune", "Region Syddanmark", ""),
        ("3008 BROSNAN RD, Lorena", "Maine", "ME"),
        ("Unit B, Norman", "Missouri", "MO"),
    ]:
        for form in filter(None, [state, code]):
            yield "geocode", {"q": f"{stem}, {form}"}, "region " + state
    for town, street, house, expected in [
        ("伊丹市", "西野7丁目", "90番", "西野七丁目"),
        ("川崎市宮前区", "宮崎5丁目", "12番29", "宮崎五丁目"),
    ]:
        yield "geocode", {"q": town + street + house}, "block " + expected
    for query, town in [
        ("Al Brasil, 117 D, Marambaia, Belém", "Belém"),
        ("15 Rue de Coulmiers 31998", "Toulouse"),
    ]:
        yield "geocode", {"q": query}, "stable " + town
    for query, address in [
        ("R Antonio Barbosa, 129 B, Centro, Campanário", "129 RUA ANTONIO BARBOSA"),
        ("Av Paraguai, 1814 A, Centro, Aquidabã", "1814 AVENIDA PARAGUAI"),
        ("Rua Francisco Antunes Ferreira, 1339 F, Centro, Coração de Jesus - MG, 39340-000, Brazil", "1339 RUA FRANCISCO ANTUNES FERREIRA"),
        ("Avenida Brasil, 501 S, Centro, Tangará da Serra - MT, 78305-100, Brazil", "501 AVENIDA BRASIL"),
        ("Av Brasil, 501 S, Centro, Tangará da Serra", "501 AVENIDA BRASIL"),
        ("rue Victor Hugo 59000 Lille", "Victor Hugo"),
    ]:
        yield "geocode", {"q": query}, "available " + address
    for endpoint in ["geocode", "autocomplete"]:
        for query, check in [
            ("12 king st w Toronto", "range"),
            ("20 Queen Street West, Toronto", "queen"),
            ("Plaza Cataluña 1 Barcelona", "barcelona"),
            ("Pl. Catalunya 1 Barcelona", "barcelona"),
            ("mountain view ca", "town"),
            ("2915 North Chester Avenue, Indianapolis, Arizona", "marked US-IN"),
            ("100 Main Street, Columbus, IN", "marked US-PA"),
            ("123 main st springfield ma", "massachusetts"),
            ("6101 South Elsie Ct, Salt Lake City", "roof"),
            ("20 bd st martin paris", "paris"),
        ]:
            yield endpoint, {"q": query}, check
    for prefix in ["", "岡山県"]:
        yield "geocode", {"q": prefix + "総社市下原字東市場923番1"}, "lot"
    yield "geocode", {"q": "Lambton Quay Auckland"}, "auckland"
    yield "geocode", {"q": "Roosevelt Blvd N"}, "street"
    yield "places", {"q": "Esso"}, "esso"
    yield "autocomplete", {"q": "Union Station, Los Angeles"}, "poi"
    yield "autocomplete", {"q": "Québec, Canada"}, "quebec"
    yield "geocode", {"q": "190 Route du Château 40330"}, "chateau"
    yield "geocode", {"q": "1 Skyview Drive, Litchfield, IL 62056"}, "litchfield"
    for postcode in ["", "62056"]:
        fields = dict(address="1 Skyview Drive", locality="Litchfield", region="IL")
        if postcode:
            fields["postcode"] = postcode
        yield "geocode", fields, "litchfield"
    for address, check in [("12 King St W", "range"), ("20 Queen Street West", "queen")]:
        yield "geocode", dict(address=address, locality="Toronto", region="ON"), check


def holds(check, hit):
    label = hit.get("label", "")
    name = hit.get("name") or ""
    fallback = hit.get("fallback", False)
    context = hit.get("context") or {}
    region = (context.get("region") or {}).get("code")
    locality = (context.get("locality") or {}).get("name")
    layer = hit.get("layer")
    if check.startswith("marked "):
        if not fallback or region != check.removeprefix("marked "):
            return False
        if region == "US-PA":
            return name == "100 Main Street" and locality in ("Columbus", "Columbus Township")
        return label.startswith("2915 North Chester Avenue, Indianapolis")
    if check.startswith("stable "):
        return check.removeprefix("stable ") in label
    if check.startswith("available "):
        return check.removeprefix("available ").casefold() in label.casefold()
    if check.startswith("region "):
        stated = check.removeprefix("region ")
        where = name if layer == "region" else (context.get("region") or {}).get("name")
        if stated == "Rio Grande do Sul":
            return fallback and hit["id"] == "openaddresses:br/pr/statewide:row:2555574"
        return fallback or where == stated
    if check.startswith("block "):
        return check.removeprefix("block ") in label and layer == "address"
    return {
        "range": hit.get("accuracy") == "interpolated" and hit["id"].startswith("osm:way:401090049:") and not fallback,
        "queen": label.startswith("20 Queen Street West") and region == "CA-ON" and hit.get("accuracy") == "rooftop" and not fallback,
        "roof": label.startswith("6101 S ELSIE CT") and hit.get("accuracy") == "rooftop" and not fallback,
        "barcelona": locality == "Barcelona" and "CATALUNYA" in name.upper() and not fallback,
        "town": layer == "locality" and name == "Mountain View" and region == "US-CA",
        "massachusetts": region == "US-MA" and label.startswith("123 "),
        "lot": hit["id"] == "openaddresses:jp/okayama:row:277153" and layer == "address",
        "auckland": hit["id"] == "osm:node:292806332" and layer == "locality" and fallback,
        "street": "roosevelt" in label.casefold(),
        "esso": layer == "poi" and name.casefold() == "esso",
        "poi": layer == "poi" and "union station" in label.casefold(),
        "paris": locality == "Paris" and label.startswith("20 "),
        "quebec": layer == "locality" and name == "Québec",
        "chateau": label.startswith("190 Route du Château"),
        "litchfield": name == "Litchfield" and fallback,
    }[check]


def fetch(server, endpoint, params):
    url = f"{server}/{endpoint}?" + urllib.parse.urlencode(params)
    with urllib.request.urlopen(url, timeout=10) as response:
        return [f["properties"] for f in json.load(response)["features"]]


def run(server, group):
    failures = 0
    checks = 0
    for endpoint, params, check in cases():
        if group and check.split()[0] not in group:
            continue
        first = None
        scores = {}
        for limit in ([5] if check.startswith("available ") else [10, 1, 3, 5, 9]):
            query = dict(params, limit=limit)
            reasons = []
            try:
                rows = fetch(server, endpoint, query)
                if not rows:
                    raise ValueError("empty answer")
                hit = rows[0]
                key = (hit["id"], hit.get("fallback", False), hit.get("accuracy"))
                if first is None:
                    first = key
                if key != first:
                    reasons.append("first answer changed")
                for row in rows:
                    score = row.get("score")
                    identity = row["id"], json.dumps(row.get("match"), sort_keys=True)
                    if type(score) not in (int, float) or not 0 <= score <= 1:
                        reasons.append(f"invalid score for {row['id']}")
                    elif scores.setdefault(identity, score) != score:
                        reasons.append(f"score changed for {row['id']}")
                if check == "marked US-PA" and len({row["label"] for row in rows}) != len(rows):
                    reasons.append("duplicate label")
                if len(rows) > limit:
                    reasons.append("too many answers")
                if not holds(check, hit):
                    reasons.append(check)
                detail = hit["label"]
            except (OSError, KeyError, ValueError) as error:
                reasons.append("response")
                detail = str(error)
            checks += 1
            failures += bool(reasons)
            print(json.dumps([endpoint, query, reasons, detail], ensure_ascii=False), flush=True)
    print(f"{checks} checks, {failures} failures", file=sys.stderr)
    return failures


if __name__ == "__main__":
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("server")
    parser.add_argument("--group", action="append", choices=sorted({c.split()[0] for _, _, c in cases()}))
    args = parser.parse_args()
    sys.exit(int(run(args.server.rstrip("/"), args.group) != 0))

#!/usr/bin/env python3
"""Build catalog/regions.json, the region catalog the og CLI embeds, and the
place and category tables beside it.

Each upstream is pinned the way a submodule pins a commit: `update` fetches
it, writes a trimmed snapshot to catalog/upstream/ and records the snapshot's
sha256 in catalog/sources.lock.json. `generate` is offline: it reads only the
snapshots, catalog/curation.toml and catalog/upstream/extract-areas.json, so
two runs give byte-identical output.
`check` regenerates in memory and fails if anything drifted.

    python -I catalog/catalog.py update geofabrik|openaddresses|overture|id-tagging-schema|id-tagging-schema-words|organicmaps|cldr|wikidata|all
    python -I catalog/catalog.py generate
    python -I catalog/catalog.py check
    python -I catalog/catalog.py moved

`moved` lists the Geofabrik links that moved since the pin.

`generate` and `check` need only the standard library. `update overture`
needs the packages in catalog/requirements.txt. `update geofabrik` needs cargo,
and fetches the admin areas asset (about 2 GB) into target/admin-areas, or into
$OG_AREAS_CACHE when set, to list what each extract outline holds.
"""
import argparse, collections, datetime, email.utils, gzip, hashlib, itertools, json, os, re, subprocess, sys, time, tomllib, unicodedata
import urllib.error, urllib.parse, urllib.request
from concurrent.futures import ThreadPoolExecutor, as_completed

ROOT = os.path.dirname(os.path.dirname(os.path.abspath(__file__)))
CATALOG = os.path.join(ROOT, "catalog")
UPSTREAM = os.path.join(CATALOG, "upstream")
LOCK = os.path.join(CATALOG, "sources.lock.json")
CURATION = os.path.join(CATALOG, "curation.toml")
REGIONS = os.path.join(CATALOG, "regions.json")
LICENCES = os.path.join(CATALOG, "licences.json")
PLACES = os.path.join(CATALOG, "places.json")
CATEGORIES = os.path.join(CATALOG, "categories.json")
SOUGHT = os.path.join(CATALOG, "sought.tsv")
ASIDES = os.path.join(CATALOG, "asides.tsv")

GEOFABRIK_INDEX = "https://download.geofabrik.de/index-v1-nogeom.json"
GEOFABRIK_SHAPES = "https://download.geofabrik.de/index-v1.json"
GEOFABRIK_PREFIX = "https://download.geofabrik.de/"
PBF_SUFFIX = "-latest.osm.pbf"
PLANET = "https://planet.openstreetmap.org/pbf/planet-latest.osm.pbf"
OA_DATA = "https://batch.openaddresses.io/api/data"
OA_JOB = "https://batch.openaddresses.io/api/job/{}"
ID_SCHEMA_PACKAGE = "https://registry.npmjs.org/@openstreetmap/id-tagging-schema/latest"
ID_SCHEMA_PRESETS = "https://cdn.jsdelivr.net/npm/@openstreetmap/id-tagging-schema@{}/dist/presets.min.json"
ID_SCHEMA_TRANSLATIONS = "https://cdn.jsdelivr.net/npm/@openstreetmap/id-tagging-schema@{}/dist/translations/{}.min.json"
OM_HEAD = "https://api.github.com/repos/organicmaps/organicmaps/commits/master"
OM_CATEGORIES = "https://raw.githubusercontent.com/organicmaps/organicmaps/{}/data/categories.txt"
OM_STRINGS = "https://raw.githubusercontent.com/organicmaps/organicmaps/{}/data/strings/strings.txt"
OM_TYPE_NAMES = "https://raw.githubusercontent.com/organicmaps/organicmaps/{}/data/strings/types_strings.txt"
# The languages of the real searches that sought.tsv was checked against. They say themselves what people type.
SEARCHED = frozenset(("de", "en", "es", "fr", "it", "nl", "pt"))
# Texts of the Organic Maps app that people also type beside what they look for, and what each says there.
OM_ASIDES = {"near_me_sorttype": "here", "downloader_near_me_subtitle": "here", "editor_time_title": "about",
             "phone_number": "about", "phone": "about", "address": "about", "website": "about"}
CLDR_RELEASE = "https://api.github.com/repos/unicode-org/cldr-json/releases/latest"
CLDR_LOCALES = "https://raw.githubusercontent.com/unicode-org/cldr-json/{}/cldr-json/cldr-core/availableLocales.json"
CLDR_LISTS = "https://raw.githubusercontent.com/unicode-org/cldr-json/{}/cldr-json/cldr-misc-full/main/{}/listPatterns.json"
WIKIDATA_DUMPS = "https://dumps.wikimedia.org/wikidatawiki/entities/"
WIKIDATA_LEXEMES = WIKIDATA_DUMPS + "{0}/wikidata-{0}-lexemes.json.gz"
NOUN, PLURAL, DEFINITE = "Q1084", "Q146786", "Q53997851"
# The cases of a noun but the nominative, which is the one people type.
OTHER_CASES = frozenset(("Q146233", "Q145599", "Q146078", "Q192997", "Q185077", "Q474668", "Q202142", "Q665684", "Q281954", "Q179230", "Q2114906"))
OVERTURE_BUCKET = "overturemaps-us-west-2"
OVERTURE_LIST = "https://overturemaps-us-west-2.s3.amazonaws.com/?list-type=2&prefix={}&delimiter=/"
OVERTURE_THEMES = (("places", "places", "place"), ("addresses", "addresses", "address"))

SNAPSHOTS = {name: f"upstream/{name}.json" for name in ("geofabrik", "geofabrik-outlines", "openaddresses", "overture",
                                                       "id-tagging-schema", "id-tagging-schema-words", "organicmaps", "organicmaps-types",
                                                       "organicmaps-strings", "organicmaps-cuisines", "cldr-and", "wikidata-endings")}
EXTRACT_AREAS = os.path.join(UPSTREAM, "extract-areas.json")
KINDS = ("world", "continent", "country", "subregion", "group")
USER_AGENT = "og-catalog (https://github.com/nexa-ca/open-geocode)"
SIZE_CHANGE = 0.20


def log(*parts):
    print(*parts, file=sys.stderr, flush=True)


# --- HTTP ---------------------------------------------------------------

def request(url, method="GET", tries=5):
    """One HTTP request with retries on transient failures."""
    url = urllib.parse.quote(url, safe=":/?&=%#~+,;@!$'()*")  # Some source paths are not ASCII.
    for attempt in range(tries):
        try:
            req = urllib.request.Request(url, method=method, headers={"User-Agent": USER_AGENT})
            with urllib.request.urlopen(req, timeout=120) as resp:
                return resp, resp.read()
        except urllib.error.HTTPError as e:
            if e.code not in (429, 500, 502, 503, 504) or attempt == tries - 1:
                raise
        except (urllib.error.URLError, TimeoutError, ConnectionError):
            if attempt == tries - 1:
                raise
        time.sleep(2 ** attempt)


def get_json(url):
    return json.loads(request(url)[1])


def head(url):
    """Size and modification time of a download, following redirects."""
    resp, _ = request(url, method="HEAD")
    modified = email.utils.parsedate_to_datetime(resp.headers["Last-Modified"])
    return dict(url=resp.url, bytes=int(resp.headers["Content-Length"]),
                updated=modified.astimezone(datetime.timezone.utc).strftime("%Y-%m-%dT%H:%M:%SZ"))


def now():
    return datetime.datetime.now(datetime.timezone.utc).strftime("%Y-%m-%dT%H:%M:%SZ")


# --- Files --------------------------------------------------------------

def line(value):
    return json.dumps(value, ensure_ascii=False, separators=(",", ":"))


def snapshot_text(meta, key, items):
    """A snapshot: metadata first, then one item per line so diffs stay readable."""
    head_lines = [f"{json.dumps(k)}:{line(v)}" for k, v in meta.items()]
    if isinstance(items, dict):
        body = [f"{json.dumps(k, ensure_ascii=False)}:{line(v)}" for k, v in items.items()]
        open_, close = "{", "}"
    else:
        body = [line(v) for v in items]
        open_, close = "[", "]"
    return ("{\n" + "".join(h + ",\n" for h in head_lines)
            + f"{json.dumps(key)}:{open_}\n" + ",\n".join(body) + f"\n{close}}}\n")


def write(path, text):
    os.makedirs(os.path.dirname(path), exist_ok=True)
    with open(path, "w", encoding="utf-8", newline="\n") as f:
        f.write(text)


def read_bytes(path):
    with open(path, "rb") as f:
        return f.read()


def sha256(data):
    return hashlib.sha256(data).hexdigest()


def load_lock():
    if not os.path.exists(LOCK):
        return {}
    return json.loads(read_bytes(LOCK))


def save_lock(lock):
    write(LOCK, json.dumps(dict(sorted(lock.items())), indent=2) + "\n")


def pin(lock, name, text, **fields):
    """Write a snapshot and record its hash in the lock."""
    write(os.path.join(CATALOG, SNAPSHOTS[name]), text)
    lock[name] = dict(fields, snapshot=SNAPSHOTS[name], sha256=sha256(text.encode("utf-8")))


def load_snapshot(name):
    path = os.path.join(CATALOG, SNAPSHOTS[name])
    return json.loads(read_bytes(path)) if os.path.exists(path) else None


# --- Update: Geofabrik --------------------------------------------------

def iso_codes(value):
    """ISO codes of an index entry as a list. The index's format names a list;
    since November 2026 the index sends them joined by commas (`HT,DO`)."""
    return [c.strip() for c in value.split(",")] if isinstance(value, str) else list(value)


def update_geofabrik(lock):
    raw = request(GEOFABRIK_INDEX)[1]
    features = [f["properties"] for f in json.loads(raw)["features"]]
    log(f"geofabrik: {len(features)} regions in the index, reading sizes")
    urls = [f["urls"]["pbf"] for f in features] + [PLANET]
    sizes = {}
    # Geofabrik asks for polite use: a few requests at a time.
    with ThreadPoolExecutor(4) as pool:
        futures = {pool.submit(head, url): url for url in urls}
        for done, future in enumerate(as_completed(futures), 1):
            sizes[futures[future]] = future.result()
            if done % 100 == 0:
                log(f"  {done}/{len(urls)}")
    regions = []
    for f in sorted(features, key=lambda f: f["id"]):
        pbf = f["urls"]["pbf"]
        entry = dict(id=f["id"], parent=f.get("parent"), name=f["name"], pbf=pbf)
        if f.get("iso3166-1:alpha2"):
            entry["iso3166_1"] = iso_codes(f["iso3166-1:alpha2"])
        if f.get("iso3166-2"):
            entry["iso3166_2"] = iso_codes(f["iso3166-2"])
        entry.update(bytes=sizes[pbf]["bytes"], updated=sizes[pbf]["updated"])
        regions.append(entry)
    planet = sizes[PLANET]
    meta = dict(source=GEOFABRIK_INDEX,
                planet=dict(url=PLANET, resolved=planet["url"], bytes=planet["bytes"], updated=planet["updated"]))
    text = snapshot_text(meta, "regions", regions)
    pin(lock, "geofabrik", text, index=GEOFABRIK_INDEX, index_sha256=sha256(raw), planet=PLANET, fetched=now())
    shapes = request(GEOFABRIK_SHAPES)[1]
    outlines = {f["properties"]["id"]: f["geometry"] for f in json.loads(shapes)["features"]}
    text = snapshot_text(dict(source=GEOFABRIK_SHAPES), "regions", dict(sorted(outlines.items())))
    pin(lock, "geofabrik-outlines", text, index=GEOFABRIK_SHAPES, index_sha256=sha256(shapes), fetched=now())
    refresh_extract_areas()


def refresh_extract_areas():
    """Lists what each pinned outline holds in the admin areas asset, and refreshes the outlines og embeds."""
    cache = os.environ.get("OG_AREAS_CACHE") or os.path.join(ROOT, "target", "admin-areas")
    outlines = os.path.join(UPSTREAM, "geofabrik-outlines.json")
    log(f"geofabrik: listing what each outline holds, with the admin areas asset in {cache}")
    subprocess.run(["cargo", "run", "--release", "--locked", "--quiet", "--bin", "open-geocode", "--",
                    "areas", "cover", "--cache", cache, "--outlines", outlines, "--output", EXTRACT_AREAS],
                   cwd=ROOT, check=True)
    subprocess.run(["cargo", "test", "--release", "--locked", "--lib", "the_compressed_catalogs_are_current"],
                   cwd=ROOT, check=True, env={**os.environ, "OG_UPDATE_CONTRACT": "1"}, stdout=sys.stderr)


# --- Update: OpenAddresses ----------------------------------------------

def oa_license(data, layer_name):
    """The license block for one address layer of a source file, either schema."""
    for layer in (data.get("layers") or {}).get("addresses") or []:
        if layer.get("name") == layer_name and isinstance(layer.get("license"), (dict, str)):
            return layer["license"]
    return data.get("license")


def public_license_url(url):
    try:
        parts = urllib.parse.urlsplit(url)
    except ValueError:
        return url.split("?", 1)[0].split("#", 1)[0]
    query = urllib.parse.parse_qsl(parts.query, keep_blank_values=True)
    keys = {key.lower() for key, _ in query}
    if not keys.intersection(("x-amz-signature", "x-amz-credential", "awsaccesskeyid")):
        return url
    host = parts.hostname or ""
    item = parts.path.split("/", 2)[1] if parts.path.startswith("/") else ""
    if (host.startswith("ago-item-storage.s3.") and host.endswith(".amazonaws.com")
            and len(item) == 32 and all(c in "0123456789abcdef" for c in item.lower())):
        return f"https://www.arcgis.com/sharing/rest/content/items/{item}/data"
    signing = {"awsaccesskeyid", "signature", "expires"}
    unsigned = [(key, value) for key, value in query
                if key.lower() not in signing and not key.lower().startswith("x-amz-")]
    return urllib.parse.urlunsplit(parts._replace(query=urllib.parse.urlencode(unsigned)))


def trim_license(lic):
    if not lic:
        return None
    if isinstance(lic, str):
        return dict(name=lic)
    out = {}
    for src, dst in (("text", "name"), ("url", "url"), ("attribution", "attribution"),
                     ("attribution name", "attribution_name"), ("share-alike", "share_alike")):
        if lic.get(src) not in (None, ""):
            out[dst] = public_license_url(lic[src]) if src == "url" and isinstance(lic[src], str) else lic[src]
    return out or None


def bbox(bounds):
    if not bounds:
        return None
    points = [p for ring in bounds["coordinates"] for p in ring]
    return [min(p[0] for p in points), min(p[1] for p in points),
            max(p[0] for p in points), max(p[1] for p in points)]


def update_openaddresses(lock):
    datasets = [d for d in get_json(OA_DATA) if d["layer"] == "addresses"]
    log(f"openaddresses: {len(datasets)} address data sets, reading jobs")
    jobs = {}
    with ThreadPoolExecutor(8) as pool:
        futures = {pool.submit(get_json, OA_JOB.format(d["job"])): d["job"] for d in datasets}
        for done, future in enumerate(as_completed(futures), 1):
            jobs[futures[future]] = future.result()
            if done % 500 == 0:
                log(f"  {done}/{len(datasets)}")
    # Older jobs carry no license; it is in the source file at the job's commit.
    need = sorted({jobs[d["job"]]["source"] for d in datasets
                   if jobs[d["job"]]["status"] == "Success" and not jobs[d["job"]].get("license")})
    log(f"  reading {len(need)} source files for licenses")
    def source_file(url):
        try:
            return get_json(url)
        except urllib.error.HTTPError as e:
            if e.code == 404:
                return {}  # The commit or branch is gone; the license stays unknown.
            raise

    sources = {}
    with ThreadPoolExecutor(8) as pool:
        for url, data in zip(need, pool.map(source_file, need)):
            sources[url] = data
    rows, skipped = [], 0
    for d in datasets:
        job = jobs[d["job"]]
        if job["status"] != "Success":
            skipped += 1
            continue
        url = job["source"]
        lic = job.get("license") or oa_license(sources[url], d["name"])
        commit = urllib.parse.urlparse(url).path.split("/")[3]
        row = dict(source=d["source"], name=d["name"], job=d["job"], rows=job["count"],
                   bytes=job.get("size") if job.get("size") is not None else d.get("size"),
                   bbox=bbox(job.get("bounds")),
                   license=trim_license(lic), commit=commit)
        rows.append({k: v for k, v in row.items() if v is not None})
    rows.sort(key=lambda r: (r["source"], r["name"], r["job"]))
    unlicensed = sum(1 for r in rows if "license" not in r)
    log(f"  kept {len(rows)}, skipped {skipped} without a successful job, {unlicensed} with no license found")
    text = snapshot_text(dict(source=OA_DATA), "datasets", rows)
    pin(lock, "openaddresses", text, api=OA_DATA, fetched=now())


# --- Update: iD tagging schema ------------------------------------------

def update_id_tagging_schema(lock):
    version = get_json(ID_SCHEMA_PACKAGE)["version"]
    url = ID_SCHEMA_PRESETS.format(version)
    presets = get_json(url)
    log(f"id-tagging-schema {version}: {len(presets)} presets")
    rows = {}
    for pid, preset in sorted(presets.items()):
        if pid.startswith("@") or not preset.get("tags"):
            continue
        row = dict(tags=preset["tags"], geometry=preset.get("geometry", []))
        if "matchScore" in preset:
            row["match_score"] = preset["matchScore"]
        if preset.get("searchable") is False:
            row["searchable"] = False
        rows[pid] = row
    text = snapshot_text(dict(source=url, version=version), "presets", rows)
    pin(lock, "id-tagging-schema", text, package=ID_SCHEMA_PACKAGE, version=version, fetched=now())


GROUP_FIELDS = ("cuisine", "sport")


def inherited(presets, pid, prop):
    """A preset's `fields` or `moreFields`, from the nearest ancestor when it states none, as iD reads them."""
    while pid:
        if prop in presets.get(pid, {}):
            return presets[pid][prop]
        pid = pid.rpartition("/")[0]
    return []


def update_id_tagging_schema_words(lock):
    # The presets snapshot's version, so words and tags describe the same presets.
    version = lock["id-tagging-schema"]["version"]
    presets = get_json(ID_SCHEMA_PRESETS.format(version))
    languages = sorted(get_json(ID_SCHEMA_TRANSLATIONS.format(version, "index")))
    log(f"id-tagging-schema-words {version}: {len(languages)} languages")
    with ThreadPoolExecutor(8) as pool:
        translations = dict(zip(languages, pool.map(
            lambda lang: get_json(ID_SCHEMA_TRANSLATIONS.format(version, lang))[lang].get("presets", {}), languages)))
    # Words of searchable places, and of each bare key preset ("shop") to name its key's group.
    places = {pid for pid, p in json.loads(places_text())["presets"].items() if counted(p)}
    rows, labels = {}, {field: {} for field in GROUP_FIELDS}
    for lang, block in translations.items():
        for field in GROUP_FIELDS:
            label = block.get("fields", {}).get(field, {}).get("label", "").strip()
            if label:
                labels[field][lang] = label
    for pid, preset in sorted(presets.items()):
        if pid.startswith("@") or not preset.get("tags") or (pid not in places and "/" in pid):
            continue
        fields = set(inherited(presets, pid, "fields")) | set(inherited(presets, pid, "moreFields"))
        words = {}
        for lang, block in translations.items():
            entry = block.get("presets", {}).get(pid)
            if not entry:
                continue
            # Built files hold lists; the source format also allows a separated string.
            terms, aliases = entry.get("terms", []), entry.get("aliases", [])
            terms = terms.split(",") if isinstance(terms, str) else terms
            aliases = aliases.split("\n") if isinstance(aliases, str) else aliases
            name = (entry.get("name") or "").strip() or None
            rest = list(dict.fromkeys(w.strip() for w in aliases + terms if w.strip() and w.strip() != name))
            if name or rest:
                words[lang] = [name] + rest
        rows[pid] = dict(add_tags=preset.get("addTags", {}), fields=[f for f in GROUP_FIELDS if f in fields], words=words)
    meta = dict(source=ID_SCHEMA_TRANSLATIONS.format(version, "{}"), version=version, languages=languages,
                field_labels=labels)
    text = snapshot_text(meta, "presets", rows)
    pin(lock, "id-tagging-schema-words", text, version=version, fetched=now())


# --- Update: map category groups ----------------------------------------

def category_groups(text):
    """The `@group` blocks of a categories.txt and the types that name each group.

    Blocks end at a blank line. A group block starts `@name`; a type block
    starts `type|type|@group`, and only its group references are kept.
    """
    groups, members = {}, {}
    for block in text.split("\n\n"):
        lines = [ln for ln in block.split("\n") if ln.strip() and not ln.startswith("#")]
        if not lines:
            continue
        head, rest = lines[0].strip(), lines[1:]
        if head.startswith("@"):
            words = {}
            for ln in rest:
                lang, _, synonyms = ln.partition(":")
                words[lang.strip()] = [w.strip() for w in synonyms.split("|") if w.strip()]
            groups[head[1:]] = words
            continue
        parts = head.split("|")
        for ref in (p[1:] for p in parts if p.startswith("@")):
            members.setdefault(ref, []).extend(p for p in parts if not p.startswith("@"))
    unknown = sorted(set(members) - set(groups))
    if unknown:
        raise SystemExit(f"organicmaps: types name undefined groups {', '.join(unknown)}")
    return {name: dict(types=sorted(set(members.get(name, []))), words=groups[name]) for name in sorted(groups)}


def category_types(text):
    """The words of each type block of a categories.txt, by its types: `{"shop-bakery|shop-pastry": {"en": ["3Bakery"]}}`."""
    types = {}
    for block in text.split("\n\n"):
        lines = [ln for ln in block.split("\n") if ln.strip() and not ln.startswith("#")]
        named = [p for p in lines[0].strip().split("|") if not p.startswith("@")] if lines else []
        if named:
            words = types.setdefault("|".join(named), {})
            for ln in lines[1:]:
                lang, _, synonyms = ln.partition(":")
                words[lang.strip()] = [w.strip() for w in synonyms.split("|") if w.strip()]
    return types


def update_organicmaps(lock):
    commit = get_json(OM_HEAD)["sha"]
    url = OM_CATEGORIES.format(commit)
    text = request(url)[1].decode("utf-8")
    groups, types = category_groups(text), category_types(text)
    log(f"organicmaps {commit[:12]}: {len(groups)} groups, {len(types)} types")
    for name, key, rows in (("organicmaps", "groups", groups), ("organicmaps-types", "types", types)):
        pin(lock, name, snapshot_text(dict(source=url, commit=commit), key, rows),
            repository="https://github.com/organicmaps/organicmaps", commit=commit,
            file="data/categories.txt", licence="Apache-2.0", fetched=now())
    url = OM_STRINGS.format(commit)
    strings = app_strings(request(url)[1].decode("utf-8"), OM_ASIDES)
    pin(lock, "organicmaps-strings", snapshot_text(dict(source=url, commit=commit), "strings", strings),
        repository="https://github.com/organicmaps/organicmaps", commit=commit,
        file="data/strings/strings.txt", licence="Apache-2.0", fetched=now())
    url = OM_TYPE_NAMES.format(commit)
    names = cuisine_names(request(url)[1].decode("utf-8"))
    pin(lock, "organicmaps-cuisines", snapshot_text(dict(source=url, commit=commit), "cuisines", names),
        repository="https://github.com/organicmaps/organicmaps", commit=commit,
        file="data/strings/types_strings.txt", licence="Apache-2.0", fetched=now())


def app_strings(text, keys):
    """The translations of some texts of an app's strings.txt: `{"address": {"en": "Address", "de": "Adresse"}}`."""
    strings, at = {}, None
    for ln in map(str.strip, text.split("\n")):
        if ln.startswith("[") and ln.endswith("]"):
            at = strings.setdefault(ln[1:-1], {}) if ln[1:-1] in keys else None
        elif at is not None and " = " in ln:
            lang, _, words = ln.partition(" = ")
            if lang not in ("tags", "comment"):
                at[lang] = words.strip()
    missing = sorted(set(keys) - set(strings))
    if missing:
        raise SystemExit(f"organicmaps: strings.txt has no {', '.join(missing)}")
    return strings


def cuisine_names(text):
    """What an app calls each kitchen or dish that a map states as `cuisine`: `{"sushi": {"ja": "\u5bff\u53f8"}}`."""
    opens = "type.cuisine."
    keys = re.findall(rf"^\s*\[({re.escape(opens)}\w+)\]", text, re.M)
    return {key.removeprefix(opens): by_lang for key, by_lang in app_strings(text, keys).items()}


# --- Update: CLDR -------------------------------------------------------

def update_cldr(lock):
    version = get_json(CLDR_RELEASE)["tag_name"]
    languages = [lang for lang in get_json(CLDR_LOCALES.format(version))["availableLocales"]["full"] if "-" not in lang and lang != "und"]

    def words(lang):
        lists = get_json(CLDR_LISTS.format(version, lang))["main"][lang]["listPatterns"]
        return and_words(p["2"] for kind, p in lists.items() if kind.startswith("listPattern-type-standard"))

    with ThreadPoolExecutor(8) as pool:
        rows = {lang: ws for lang, ws in zip(languages, pool.map(words, languages)) if ws}
    log(f"cldr {version}: {len(rows)} languages")
    text = snapshot_text(dict(source=CLDR_LISTS.format(version, "{}"), version=version), "and", rows)
    pin(lock, "cldr-and", text, version=version, licence="Unicode-3.0", fetched=now())


def and_words(patterns):
    """The words that join two things in the patterns of a language: `{0} and {1}`. `a(n)` stands for both a and an."""
    words = set()
    for pattern in patterns:
        word = pattern.replace("{0}", " ").replace("{1}", " ").strip()
        short, _, more = word.partition("(")
        words |= {short, short + more.rstrip(")")}
    return sorted(w for w in words if any(c.isalpha() for c in w) and " " not in w)


# --- Update: Wikidata ---------------------------------------------------

def update_wikidata(lock):
    """The endings plurals have in each language, learned from the word forms of Wikidata (680 MB, read as it comes)."""
    days = sorted(re.findall(r'href="(\d{8})/"', request(WIKIDATA_DUMPS)[1].decode("utf-8")), reverse=True)

    def has_lexemes(day):
        try:
            return head(WIKIDATA_LEXEMES.format(day))
        except urllib.error.HTTPError:
            return None

    day = next(filter(has_lexemes, days))
    url = WIKIDATA_LEXEMES.format(day)
    with urllib.request.urlopen(urllib.request.Request(url, headers={"User-Agent": USER_AGENT}), timeout=120) as resp:
        endings = plural_endings(noun_plurals(gzip.GzipFile(fileobj=resp)))
    log(f"wikidata {day}: endings of {len(endings)} languages")
    pin(lock, "wikidata-endings", snapshot_text(dict(source=url), "endings", endings), dump=day, licence="CC0-1.0", fetched=now())


def noun_plurals(lines):
    """(language, a noun, its plural as it is typed) of a dump of lexemes, one lexeme a line."""
    for ln in lines:
        if PLURAL.encode() not in ln or NOUN.encode() not in ln:
            continue
        lexeme = json.loads(ln.rstrip().rstrip(b","))
        if lexeme["lexicalCategory"] != NOUN:
            continue
        for form in lexeme["forms"]:
            features = set(form["grammaticalFeatures"])
            if PLURAL in features and DEFINITE not in features and not features & OTHER_CASES:
                for lang, lemma in lexeme["lemmas"].items():
                    if lang in form["representations"]:
                        yield base_language(lang), lemma["value"], form["representations"][lang]["value"]


def plural_endings(nouns, least=100, share=0.003, read=0.7):
    """How nouns become plurals, `{language: [[ending of one, ending of many]]}`, the commonest change first.

    A change counts when `share` of a language's nouns take it. Every fifth noun is kept aside, and a language is left out when the
    changes read fewer than `read` of those plurals back, as Finnish and Hebrew, or when it has fewer than `least` nouns."""
    pairs = {}
    for lang, one, many in nouns:
        one, many = typed_key(one), typed_key(many)
        if one and many and one != many and " " not in one:
            pairs.setdefault(lang, set()).add((one, many))
    endings = {}
    for lang, met in sorted(pairs.items()):
        met = sorted(met)
        aside, taught = met[::5], [p for i, p in enumerate(met) if i % 5]
        changes = collections.Counter(filter(None, (change(*p) for p in taught)))
        kept = [c for c, n in sorted(changes.items(), key=lambda c: (-c[1], c[0])) if n >= share * len(taught)]
        right = sum(any(many.endswith(m) and many[:len(many) - len(m)] + o == one for o, m in kept) for one, many in aside)
        if len(met) >= least and right >= read * len(aside):
            endings[lang] = [list(c) for c in kept]
    return endings


def change(one, many):
    """What a plural changes at the end of a word: city and cities differ by y and ies. None when more than an ending differs."""
    same = len(os.path.commonprefix((one, many)))
    ends = one[same:], many[same:]
    return ends if same >= 2 and len(ends[0]) <= 2 and len(ends[1]) <= 4 else None


def typed_key(word):
    """A word as og compares it: lower case, no accents, and what is written apart, as the Persian plural, apart."""
    word = unicodedata.normalize("NFKD", word.casefold())
    word = "".join(c for c in word if not unicodedata.combining(c)).replace("\u0131", "i")
    return " ".join("".join(c if c.isalnum() else " " for c in word).split())


# --- Update: Overture ---------------------------------------------------

GRID = 4  # cells per degree for the point index


def overture_files(release, theme, kind):
    """Keys and sizes of one theme's parquet files, from the public bucket listing."""
    import xml.etree.ElementTree as ET
    ns = "{http://s3.amazonaws.com/doc/2006-03-01/}"
    prefix = f"release/{release}/theme={theme}/type={kind}/"
    keys, token = [], None
    while True:
        url = OVERTURE_LIST.format(prefix)
        if token:
            url += "&continuation-token=" + urllib.parse.quote(token)
        root = ET.fromstring(request(url)[1])
        keys += [c.find(ns + "Key").text for c in root.iter(ns + "Contents")
                 if c.find(ns + "Key").text.endswith(".parquet")]
        next_token = root.find(ns + "NextContinuationToken")
        if next_token is None:
            return keys
        token = next_token.text


def overture_releases():
    import xml.etree.ElementTree as ET
    ns = "{http://s3.amazonaws.com/doc/2006-03-01/}"
    root = ET.fromstring(request(OVERTURE_LIST.format("release/"))[1])
    return sorted(p.find(ns + "Prefix").text.split("/")[1] for p in root.iter(ns + "CommonPrefixes"))


class Shapes:
    """Region polygons with a grid of cells each one fully covers or only touches.

    A point in a covered cell is inside without a test; only points in
    touched cells are tested against the polygon, so counts stay exact.
    """

    def __init__(self, features):
        import numpy as np, shapely
        self.np, self.shapely = np, shapely
        self.nx, self.ny = 360 * GRID, 180 * GRID
        self.ids, self.geoms, self.inside, self.edge = [], [], [], []
        with ThreadPoolExecutor(os.cpu_count()) as pool:
            for rid, geom, inside, edge in pool.map(self._prepare, features):
                self.ids.append(rid)
                self.geoms.append(geom)
                self.inside.append(inside)
                self.edge.append(edge)

    def _prepare(self, feature):
        np, shapely = self.np, self.shapely
        geom = shapely.geometry.shape(feature["geometry"])
        shapely.prepare(geom)
        minx, miny, maxx, maxy = geom.bounds
        xs = np.arange(self._ix(minx), self._ix(maxx) + 1)
        ys = np.arange(self._iy(miny), self._iy(maxy) + 1)
        gx, gy = (a.ravel() for a in np.meshgrid(xs, ys))
        boxes = shapely.box(gx / GRID - 180, gy / GRID - 90, (gx + 1) / GRID - 180, (gy + 1) / GRID - 90)
        inside = shapely.contains_properly(geom, boxes)
        edge = shapely.intersects(geom, boxes) & ~inside
        cells = gx * self.ny + gy
        return feature["properties"]["id"], geom, np.sort(cells[inside]), np.sort(cells[edge])

    def _ix(self, x):
        return min(max(int((x + 180) * GRID), 0), self.nx - 1)

    def _iy(self, y):
        return min(max(int((y + 90) * GRID), 0), self.ny - 1)

    def count(self, x, y):
        """Points inside each region, in the order of self.ids."""
        np, shapely = self.np, self.shapely
        if len(x) and (x.min() < -180 or x.max() > 180 or y.min() < -90 or y.max() > 90):
            raise SystemExit("overture: a point lies outside -180..180, -90..90")
        ix = np.clip(((x + 180) * GRID).astype(np.int64), 0, self.nx - 1)
        iy = np.clip(((y + 90) * GRID).astype(np.int64), 0, self.ny - 1)
        cell = ix * self.ny + iy
        order = np.argsort(cell, kind="stable")
        per_cell = np.bincount(cell, minlength=self.nx * self.ny)
        starts = np.concatenate(([0], np.cumsum(per_cell)[:-1]))
        out = []
        for geom, inside, edge in zip(self.geoms, self.inside, self.edge):
            n = int(per_cell[inside].sum())
            lens = per_cell[edge]
            total = int(lens.sum())
            if total:
                # Indices of every point in the touched cells, without a Python loop.
                offsets = np.repeat(starts[edge] - np.concatenate(([0], np.cumsum(lens)[:-1])), lens)
                idx = order[offsets + np.arange(total)]
                n += int(shapely.contains_xy(geom, x[idx], y[idx]).sum())
            out.append(n)
        return out

    def brute(self, i, x, y):
        return int(self.shapely.contains_xy(self.geoms[i], x, y).sum())


def update_overture(lock):
    import duckdb
    releases = overture_releases()
    release = releases[-1]
    log(f"overture: releases {', '.join(releases)}; pinning {release}")
    raw = request(GEOFABRIK_SHAPES)[1]
    shapes = Shapes(json.loads(raw)["features"])
    log(f"  {len(shapes.ids)} region polygons indexed")
    counts = {theme: [0] * len(shapes.ids) for theme, _, _ in OVERTURE_THEMES}
    totals = {theme: 0 for theme, _, _ in OVERTURE_THEMES}
    work = [(theme, key) for theme, t, k in OVERTURE_THEMES for key in overture_files(release, t, k)]

    def fetch(item):
        con = duckdb.connect()
        con.execute("LOAD httpfs; LOAD spatial; SET s3_region='us-west-2'; SET threads=4;")
        url = f"s3://{OVERTURE_BUCKET}/{item[1]}"
        cols = con.execute(f"SELECT ST_X(geometry) AS x, ST_Y(geometry) AS y FROM read_parquet('{url}')").fetchnumpy()
        con.close()
        return item, cols["x"], cols["y"]

    con = duckdb.connect()
    con.execute("INSTALL httpfs; INSTALL spatial;")
    con.close()
    started, checked = time.time(), False
    with ThreadPoolExecutor(3) as pool:
        futures = [pool.submit(fetch, item) for item in work]
        for done, future in enumerate(as_completed(futures), 1):
            (theme, key), x, y = future.result()
            got = shapes.count(x, y)
            if not checked:
                # The grid must agree with testing every point, on a few regions.
                for i in range(0, len(shapes.ids), max(1, len(shapes.ids) // 5)):
                    if got[i] != shapes.brute(i, x, y):
                        raise SystemExit(f"overture: grid count disagrees for {shapes.ids[i]}")
                checked = True
            counts[theme] = [a + b for a, b in zip(counts[theme], got)]
            totals[theme] += len(x)
            log(f"  {done}/{len(work)} {theme} {len(x)} points, {time.time() - started:.0f}s")
    by_id = {rid: [counts["places"][i], counts["addresses"][i]] for i, rid in enumerate(shapes.ids)}
    meta = dict(release=release, boundaries=GEOFABRIK_SHAPES, boundaries_sha256=sha256(raw),
                columns=["places", "addresses"], planet=[totals["places"], totals["addresses"]])
    text = snapshot_text(meta, "counts", dict(sorted(by_id.items())))
    pin(lock, "overture", text, release=release, bucket=f"s3://{OVERTURE_BUCKET}/release/{release}/",
        boundaries=GEOFABRIK_SHAPES, boundaries_sha256=sha256(raw), fetched=now())


# --- Generate -----------------------------------------------------------

class Curation:
    """curation.toml: tables of decisions, each with a `why`."""

    SECTIONS = ("names", "accept_names", "iso", "covers", "kind", "parent")

    def __init__(self, path):
        with open(path, "rb") as f:
            data = tomllib.load(f)
        self.problems = []
        self.continents = self._ids(data, "continents")
        planet = data.get("planet", {})
        self._need_why("planet", planet)
        self.planet_name, self.planet_aliases = planet.get("name", "World"), planet.get("aliases", [])
        self.tables = {s: {} for s in self.SECTIONS}
        for section in self.SECTIONS:
            for group, table in data.get(section, {}).items():
                self._need_why(f"{section}.{group}", table)
                entries = table.get("ids", []) if section == "accept_names" else table.get("set", {})
                for rid in entries:
                    if rid in self.tables[section]:
                        self.problems.append(f"curation: {rid} is decided twice in [{section}]")
                    self.tables[section][rid] = True if section == "accept_names" else entries[rid]

    def _ids(self, data, key):
        table = data.get(key, {})
        self._need_why(key, table)
        return list(table.get("ids", []))

    def _need_why(self, where, table):
        if table and not str(table.get("why", "")).strip():
            self.problems.append(f"curation: [{where}] has no why")

    def ids(self):
        out = set(self.continents)
        for table in self.tables.values():
            out.update(table)
        return out


def ancestry_code(code):
    """The country part of an ISO code: FR for FR-973, FR for FR."""
    return code.split("-")[0]


def oa_code(source):
    """An OpenAddresses source path as an ISO code: ca/on/x is CA-ON, fr/countrywide is FR."""
    parts = source.split("/")
    return parts[0].upper() if len(parts) == 2 else f"{parts[0].upper()}-{parts[1].upper()}"


def within(code, region_codes):
    return any(code == c or ("-" not in c and code.startswith(c + "-")) for c in region_codes)


def above(code, region_codes):
    return any("-" in c and code == ancestry_code(c) for c in region_codes)


def region_folder(url):
    """The folder a Geofabrik extract lives in, `europe/germany` for
    `europe/germany/germany-latest.osm.pbf`. Region ids and parents are read
    from it, so a link of any other shape stops the generator rather than
    renaming regions."""
    path = url[len(GEOFABRIK_PREFIX):] if url.startswith(GEOFABRIK_PREFIX) else ""
    folder, _, file = path.rpartition("/")
    if not folder or file != folder.rpartition("/")[2] + PBF_SUFFIX:
        raise SystemExit(f"geofabrik: unexpected download url {url}; "
                         f"want {GEOFABRIK_PREFIX}<folder>/<name>/<name>{PBF_SUFFIX}")
    return folder


def extract_key(codes, held, subdivisions):
    """What a region takes and leaves out of the OpenAddresses sources.

    A region with ISO codes takes them and every area whose interior point
    lies inside its extract outline. A region without codes takes every area
    its outline overlaps. Either way it leaves out the subdivisions of a taken
    country that its outline does not touch. The build keeps a row only inside
    the outline, so an area the outline crosses gives only its rows inside."""
    overlaps = set(held["overlaps"])
    wanted = list(codes) + sorted(set(held["points"]) - set(codes)) if codes else sorted(overlaps)
    takes = [c for c in dict.fromkeys(wanted) if not within(c, [o for o in wanted if o != c])]
    countries = [c for c in takes if "-" not in c]
    excludes = sorted(s for c in countries for s in subdivisions.get(c, [])
                      if s not in overlaps and not within(s, [t for t in takes if "-" in t]))
    return takes, excludes


def build(geofabrik, openaddresses, overture, curation, lock, extract_areas=None):
    """The catalog and the list of unresolved findings."""
    unresolved = list(curation.problems)
    outlines_sha = lock.get("geofabrik-outlines", {}).get("sha256")
    if extract_areas is None:
        unresolved.append("upstream/extract-areas.json is missing; run `catalog.py update geofabrik`")
        extract_areas = dict(regions={}, subdivisions={})
    elif extract_areas.get("outlines_sha256") != outlines_sha:
        unresolved.append("upstream/extract-areas.json was made from other outlines; run `catalog.py update geofabrik`")
    upstream = {r["id"]: r for r in geofabrik["regions"]}
    tops = {rid for rid, r in upstream.items() if not r["parent"]}
    continents = [c for c in curation.continents if c in tops]

    def our_id(r):
        path = region_folder(r["pbf"])
        first, _, rest = path.partition("/")
        return rest if rest and first in continents else path

    ids = {rid: our_id(r) for rid, r in upstream.items()}
    if len(set(ids.values())) != len(ids):
        raise SystemExit("geofabrik: two download urls map to the same region id")
    by_ours = {ids[rid]: r for rid, r in upstream.items()}
    known = set(by_ours) | {"planet"}
    for rid in sorted(curation.ids() - known):
        unresolved.append(f"{rid}: in curation.toml but not upstream any more")

    names, accept = curation.tables["names"], curation.tables["accept_names"]
    iso_set, covers = curation.tables["iso"], curation.tables["covers"]
    kinds, parents = curation.tables["kind"], curation.tables["parent"]

    paths = {region_folder(r["pbf"]): ids[rid] for rid, r in upstream.items()}
    regions = {}
    for rid, r in upstream.items():
        ours = ids[rid]
        parent = ids[r["parent"]] if r["parent"] else None
        # The download folder is the parent of record: the index gives US states
        # north-america as parent although they live under us/.
        prefix = region_folder(r["pbf"]).rpartition("/")[0]
        if prefix in paths and paths[prefix] != parent:
            parent = paths[prefix]
        if ours in parents:
            parent = parents[ours]
            if parent not in known:
                unresolved.append(f"{ours}: curated parent {parent} does not exist")
        elif parent is None:
            if rid in continents:
                parent = "planet"
            else:
                unresolved.append(f"{ours}: no parent upstream and no decision")
        regions[ours] = dict(up=r, parent=parent)

    def depth_kind(ours):
        parent = regions[ours]["parent"]
        if parent == "planet":
            return "continent"
        if parent in regions and regions[parent]["parent"] == "planet":
            return "country"
        return "subregion"

    for ours, reg in regions.items():
        r = reg["up"]
        reg["kind"] = kinds.get(ours) or depth_kind(ours)
        if reg["kind"] not in KINDS:
            unresolved.append(f"{ours}: unknown kind {reg['kind']}")
        a2, i2 = r.get("iso3166_1", []), r.get("iso3166_2", [])
        if ours in iso_set:
            value = iso_set[ours]
            codes = [value] if isinstance(value, str) else list(value)
        elif ours in covers:
            codes = []
        elif len(a2) + len(i2) == 1:
            codes = a2 + i2
        elif not a2 and not i2:
            codes = []
        else:
            codes = []
            unresolved.append(f"{ours}: several ISO codes upstream ({', '.join(a2 + i2)}) and no decision")
        reg["iso"] = codes[0] if codes else None
        reg["codes"] = codes + list(covers.get(ours, []))
        held = extract_areas["regions"].get(r["id"])
        if held is None:
            unresolved.append(f"{ours}: no extract outline in upstream/extract-areas.json")
            held = dict(points=[], overlaps=[])
        reg["takes"], reg["excludes"] = extract_key(reg["codes"], held, extract_areas["subdivisions"])
        # An extract at country level with no single country code may be a
        # multi-country group; somebody has to say what it is.
        if reg["kind"] == "country" and len(a2) != 1 and ours not in kinds and ours not in iso_set and ours not in covers:
            unresolved.append(f"{ours}: country level with {len(a2)} country codes and no kind or iso decision")
        name = r["name"]
        if ours in names:
            name, *aliases = names[ours]
        else:
            aliases = []
            odd = (not name.isascii()) or any(ch in name for ch in "<>/")
            if odd and ours not in accept:
                unresolved.append(f"{ours}: name {name!r} needs an English name or an accept decision")
        reg["name"], reg["aliases"] = name, aliases

    holders = {}
    for ours, reg in regions.items():
        for code in reg["codes"]:
            holders.setdefault(code, []).append(ours)
    for code, owners in sorted(holders.items()):
        if len(owners) > 1:
            unresolved.append(f"ISO {code} is on {', '.join(sorted(owners))}")

    # OpenAddresses: a data set is within a region when its code equals or is
    # below one of the region's codes, partial when it is above one.
    # One data set per source and name, at its latest job, as the Pack builder takes them.
    latest = {}
    for d in openaddresses["datasets"] if openaddresses else []:
        key = (d["source"], d["name"])
        if key not in latest or d["job"] > latest[key]["job"]:
            latest[key] = d
    datasets = list(latest.values())
    codes_of = [oa_code(d["source"]) for d in datasets]
    memo = {}

    def oa_sets(ours):
        if ours in memo:
            return memo[ours]
        if ours == "planet":
            result = (set(range(len(datasets))), set())
        else:
            reg = regions[ours]
            takes, left_out = reg["takes"], reg["excludes"]
            kept = {i for i, c in enumerate(codes_of) if not within(c, left_out)}
            inn = {i for i in kept if within(codes_of[i], takes)}
            part = {i for i in kept if above(codes_of[i], takes)} - inn
            result = (inn, part)
        memo[ours] = result
        return result

    def oa_block(ours):
        inn, part = oa_sets(ours)
        if not inn and not part:
            return None
        sized = [datasets[i]["bytes"] for i in inn if "bytes" in datasets[i]]
        block = dict(sources=len(inn), rows=sum(datasets[i]["rows"] for i in inn),
                     bytes=sum(sized), partial_sources=len(part))
        if len(sized) < len(inn):
            block["unsized_sources"] = len(inn) - len(sized)
        return block

    ov_counts = {}
    if overture:
        for rid, pair in overture["counts"].items():
            if rid in ids:
                ov_counts[ids[rid]] = pair
        ov_counts["planet"] = overture["planet"]

    def entry(ours, name, kind, parent, iso, codes, aliases, osm, takes=(), excludes=()):
        out = dict(id=ours, name=name, kind=kind, parent=parent)
        if iso:
            out["iso"] = iso
        if codes:
            out["codes"] = codes
        if takes:
            out["takes"] = list(takes)
        if excludes:
            out["excludes"] = list(excludes)
        out["aliases"] = aliases
        out["osm"] = osm
        block = oa_block(ours)
        if block:
            out["openaddresses"] = block
        if ours in ov_counts:
            places, addresses = ov_counts[ours]
            out["overture"] = dict(places=places, addresses=addresses)
        return out

    planet = geofabrik["planet"]
    out = [entry("planet", curation.planet_name, "world", None, None, [], curation.planet_aliases,
                 dict(url=planet["url"], bytes=planet["bytes"], updated=planet["updated"]))]
    for ours in sorted(regions):
        reg, r = regions[ours], regions[ours]["up"]
        out.append(entry(ours, reg["name"], reg["kind"], reg["parent"], reg["iso"], reg["codes"], reg["aliases"],
                         dict(id=r["id"], url=r["pbf"], bytes=r["bytes"], updated=r["updated"]),
                         reg["takes"], reg["excludes"]))

    pins = dict(geofabrik=lock["geofabrik"]["fetched"][:10])
    if openaddresses:
        pins["openaddresses"] = lock["openaddresses"]["fetched"][:10]
    if overture:
        pins["overture"] = overture["release"]
    text = ('{"schema":1,\n"pins":' + line(pins) + ',\n"regions":[\n'
            + ",\n".join(line(r) for r in out) + "\n]}\n")
    return text, unresolved


def generate_text():
    lock = load_lock()
    geofabrik = load_snapshot("geofabrik")
    if geofabrik is None:
        raise SystemExit("no Geofabrik snapshot; run `update geofabrik` first")
    extract_areas = json.loads(read_bytes(EXTRACT_AREAS)) if os.path.exists(EXTRACT_AREAS) else None
    return build(geofabrik, load_snapshot("openaddresses"), load_snapshot("overture"), Curation(CURATION), lock,
                 extract_areas)


def print_unresolved(unresolved):
    if unresolved:
        log(f"UNRESOLVED ({len(unresolved)}): decide each in catalog/curation.toml")
        for item in unresolved:
            log(f"  {item}")


LICENCE_TERMS = ("permitted", "restricted")


def licence_decisions(datasets):
    """curation.toml [licences]: licence texts read by hand, by source path,
    each pinned to the sha256 of the text read. The build judges every other
    text by its own rules (src/licences.rs). A decision whose text upstream
    changed stops the generator, so a stale reading never decides new terms."""
    with open(CURATION, "rb") as f:
        curation = tomllib.load(f).get("licences", {})
    texts = {}
    for d in datasets:
        lic = d.get("license") or {}
        if lic.get("name"):
            texts.setdefault(d["source"], set()).add(lic["name"])
    decisions, problems = {}, []
    for terms in LICENCE_TERMS:
        table = curation.get(terms, {})
        if table and not str(table.get("why", "")).strip():
            problems.append(f"curation: [licences.{terms}] has no why")
        for source, pin in table.get("set", {}).items():
            if source in decisions:
                problems.append(f"curation: {source} is decided twice in [licences]")
                continue
            read = [text for text in sorted(texts.get(source, ())) if sha256(text.encode("utf-8"))[:len(pin)] == pin]
            if not read:
                problems.append(f"curation: [licences.{terms}] {source}: no licence text of it hashes to {pin}; "
                                f"read its text again and pin the new hash")
                continue
            decisions[source] = dict(terms=terms, text=read[0])
    if problems:
        raise SystemExit("\n".join(problems))
    return dict(sorted(decisions.items()))


def licences_text():
    """The license of each OpenAddresses data set that states one, by source and
    name, for the Pack to credit the data sets an answer comes from, and the
    licence texts read by hand, for the build to judge them by."""
    datasets = load_snapshot("openaddresses")["datasets"]
    decisions = licence_decisions(datasets)
    rows = []
    for d in datasets:
        lic = d.get("license")
        if not lic:
            continue
        row = dict(source=d["source"], name=d["name"], licence=lic.get("name"), url=lic.get("url"),
                   attribution=lic.get("attribution"), attribution_name=lic.get("attribution_name"))
        rows.append({k: v for k, v in row.items() if v not in (None, "")})
    rows.sort(key=lambda r: (r["source"], r["name"]))
    return snapshot_text(dict(source=SNAPSHOTS["openaddresses"], decisions=decisions), "datasets", rows)


def counted(preset):
    """Whether an object of this preset of places.json can be a place."""
    return not preset.get("never") or preset.get("nameless", False)


def places_text():
    """The presets whose named objects are places, as the builder matches them:
    the searchable presets of the keys `[places]` in curation.toml counts, less
    those it never counts; and the ones that count only with a `wikidata` tag.
    An unsearchable preset of any value (`amenity=*`) is a fallback the editor
    offers for a value it has no preset of, so a bench would match it; one of
    a value (`amenity=school`) is only hidden from the editor's search, and
    its objects are places. A preset never counted is kept, marked: an object
    it matches more closely than any counted preset (`shop=vacant` against
    `shop=*`) is no place. One of `nameless` is a place without a name too, and
    never by its name if it is also of `never`."""
    with open(CURATION, "rb") as f:
        curation = tomllib.load(f).get("places", {})
    for name in ("keys", "never", "nameless", "needs_wikidata"):
        table = curation.get(name, {})
        if not str(table.get("why", "")).strip():
            raise SystemExit(f"curation: [places.{name}] has no why")
    keys = curation["keys"]["set"]
    never = curation["never"]["ids"]
    nameless = curation["nameless"]["ids"]
    needs_wikidata = curation["needs_wikidata"]["ids"]

    def under(pid, prefixes):
        return any(pid == p or pid.startswith(p + "/") for p in prefixes)

    snapshot = load_snapshot("id-tagging-schema")
    rows = {}
    for pid, preset in snapshot["presets"].items():
        key = pid.split("/")[0]
        fallback = preset.get("searchable") is False and all(v == "*" for v in preset["tags"].values())
        if key not in keys or fallback:
            continue
        if under(pid, never):
            rows[pid] = dict(tags=preset["tags"], geometry=preset["geometry"], never=True)
            if under(pid, nameless):
                rows[pid]["nameless"] = True
            continue
        allowed = keys[key]
        if allowed != "*" and not under(pid, [f"{key}/{value}" for value in allowed]):
            continue
        if not set(preset["geometry"]) & {"point", "vertex", "area"}:
            continue
        row = dict(tags=preset["tags"], geometry=preset["geometry"])
        if "match_score" in preset:
            row["match_score"] = preset["match_score"]
        if under(pid, needs_wikidata):
            row["needs_wikidata"] = True
        if under(pid, nameless):
            row["nameless"] = True
        rows[pid] = row
    meta = dict(source=SNAPSHOTS["id-tagging-schema"], version=snapshot["version"], keys=sorted(keys))
    return snapshot_text(meta, "presets", dict(sorted(rows.items())))


# Keys every place of a kind carries, so a group of them says nothing.
UNGROUPED_KEYS = ("amenity", "building")
# The format allows an emoji code (U+1F6B0) as a synonym; nobody types one.
EMOJI_CODE = "U+"


def category_tag(pid, tags):
    """The category a place of this preset is indexed under, as words. `amenity pharmacy`,
    or the key alone for a preset of any value."""
    key = pid.split("/")[0]
    value = tags.get(key, "*")
    return key if value == "*" else f"{key} {value}"


def kind_tags(pid, tags):
    """The tags that set a preset apart from others of its category, as `cuisine=thai`."""
    key = pid.split("/")[0]
    return sorted(f"{k}={v}" for k, v in tags.items() if k != key and v != "*")


def map_words(index, rows, types, never):
    """What map makers say people type for a kind of place, `{(word, language): presets}`.

    Organic Maps lists the words its own search reads for each type. The iD schema's further words reach
    wider ("coffee" is one of restaurant), so one counts only where it is given to a single kind and holds a name
    of that kind, "public toilet", or is what a country calls it: "washroom". A preset's own name is searched already and is left out, and so is a word in
    `never`, which people type for something else."""
    named, own, given, regional = {}, {}, {}, {}
    for pid in index:
        by_lang = rows.get(pid, {}).get("words", {})
        for lang, ws in by_lang.items():
            region, lang = lang, base_language(lang)
            if ws[0]:
                if region == lang or lang not in by_lang:
                    named.setdefault(lang, set()).add(fold(ws[0]))
                else:
                    regional.setdefault((fold(ws[0]), lang), set()).add(pid)
                own.setdefault((pid, lang), set()).add(fold(ws[0]))
            for w in ws:
                if w:
                    given.setdefault((fold(w), lang), set()).add(pid)
    found = {}
    for kinds, by_lang in types.items():
        paths = [t.replace("-", "/") for t in kinds.split("|")]
        pids = [p for p in paths if p in index]
        for lang, ws in by_lang.items() if pids else ():
            lang = base_language(lang)
            for w in ws:
                word = map_word(w)
                word = word[0] if isinstance(word, list) else word
                if not w.startswith(EMOJI_CODE):
                    found.setdefault((word, lang), []).extend(p for p in pids if p not in found.get((word, lang), []))
                    for pid in pids:
                        own.setdefault((pid, lang), set()).add(word)
    for (word, lang), pids in given.items():
        widest = [p for p in pids if not any(p.startswith(q + "/") for q in pids)]
        parts = word.split()
        inside = {" ".join(parts[i:j]) for i in range(len(parts)) for j in range(i + 1, len(parts) + 1)} - {word}
        if len(widest) == 1 and ((word, lang) in regional or inside & own.get((widest[0], lang), set())):
            found.setdefault((word, lang), widest)
    return {(word, lang): pids for (word, lang), pids in found.items()
            if word not in named.get(lang, ()) and word not in never.get(lang, ())}


def cuisine_words(cuisines, text, taken):
    """The names an app gives a kitchen or a dish, `{(word, language): steps}`, in the languages no real searches were
    at hand for. The steps are those `sought.tsv` gives the same cuisine most often, so sushi is followed by the
    rest of Japan in every language. A name with a remark in it is nothing people type, and a word in `taken` has its kinds."""
    known = {}
    for row in text.splitlines()[1:]:
        _, _, _, steps, searches = row.split("\t")
        first = steps.split(" > ")[0]
        if first.startswith("cuisine=") and "|" not in first:
            counts = known.setdefault(first, {})
            counts[steps] = counts.get(steps, 0) + int(searches)
    found = {}
    for cuisine, by_lang in cuisines.items():
        own = f"cuisine={cuisine}"
        counts = known.get(own, {own: 0})
        steps = max(counts, key=counts.get)
        for lang, name in by_lang.items():
            at = fold(name), base_language(lang)
            if at[1] not in SEARCHED and at not in taken and not re.search("[(,;/\uff1b\u060c\u3001]", name):
                found.setdefault(at, []).append(steps.split(" > "))
    return {at: " > ".join("|".join(dict.fromkeys(filter(None, step))) for step in itertools.zip_longest(*told))
            for at, told in found.items()}


def aside_words(text, strings):
    """What stands beside a search, by its words: it says how the place should be, that it is near or what is asked about it.
    Of two answers the more careful one counts, in the order about, here, how. With each come the languages it is said in."""
    rows = text.split("\n")
    if rows[0] != "phrase\tlanguage\tsays\tsearches" or rows[-1]:
        raise SystemExit("catalog/asides.tsv: a header and a line for each phrase, ending in a line break")
    asides = {}
    for at, row in enumerate(rows[1:-1], 2):
        phrase, language, says, searches = row.split("\t")
        if says not in ("about", "here", "how") or not language or int(searches) < 1:
            raise SystemExit(f"catalog/asides.tsv:{at}: about, here or how, a language and a count of searches")
        asides.setdefault(fold(phrase), set()).add((says, language))
    for key, by_lang in strings.items():
        for lang, phrase in by_lang.items():
            asides.setdefault(fold(phrase), set()).add((OM_ASIDES[key], base_language(lang)))
    return {phrase: [min(says)[0], sorted({lang for _, lang in says})] for phrase, says in sorted(asides.items())}


def sought_lines(text, presets, index, more=()):
    """What people type for a place or for what it sells, from `sought.tsv` and then from `more`, the words of
    `map_words` and `cuisine_words`: the kinds that are in no preset, and for each word its senses, `[languages, country, steps]`, as
    lines of JSON.

    A row's steps are ` > ` apart, and every place of one answers before the next. The kinds of a step
    are `|` apart and answer equally well: a preset, or one tag that a place has whatever else it is,
    as `cuisine=ramen`. A preset of a cuisine is read as that cuisine.
    A country is where the word has this sense when that is not wherever its language is spoken."""
    kinds, senses, wrong = {}, {}, []

    def kind(at, named):
        if "=" not in named:
            if named not in index:
                wrong.append(f"sought.tsv:{at}: no preset {named}")
                return None
            own = [t for t in kind_tags(named, presets[named]["tags"]) if t.startswith("cuisine=")]
            if not own:
                return index[named]
            named = own[0]
        elif not re.fullmatch(r"[a-z][a-z_:]*=[a-zA-Z0-9_-]+", named):
            wrong.append(f"sought.tsv:{at}: {named!r} is no tag")
            return None
        return kinds.setdefault(named.replace("=", " "), len(index) + len(kinds))

    rows = [row.split("\t") for row in text.splitlines()]
    if rows[0] != ["word", "language", "country", "steps", "searches"]:
        raise SystemExit("sought.tsv has other columns")
    met = {(fold(word), base_language(language)) for word, language, *_ in rows[1:]}
    rows += [[word, lang, "", told, ""] for (word, lang), told in dict(more).items() if (word, lang) not in met]
    for at, (word, language, country, told, _) in enumerate(rows[1:], 2):
        steps = tuple(tuple(dict.fromkeys(kind(at, named) for named in step.split("|"))) for step in told.split(" > "))
        senses.setdefault(fold(word), {}).setdefault((country, steps), set()).add(base_language(language))
    if wrong:
        raise SystemExit("\n".join(wrong))
    return ([line([category, []]) for category in kinds],
            [f"{json.dumps(word, ensure_ascii=False)}:"
             + line([[sorted(langs), country, steps] for (country, steps), langs in sorted(told.items())])
             for word, told in sorted(senses.items())])


def fold(word):
    return " ".join(word.lower().split())


def map_word(word):
    """A synonym as a word, or as [word, minimum prefix length] when a leading digit sets one."""
    if len(word) > 1 and word[0] in "123456789":
        return [fold(word[1:]), int(word[0])]
    return fold(word)


def base_language(lang):
    """The language of a code without its region or variant: en-AU and be@tarask are en and be."""
    return re.split(r"[-_@]", lang, maxsplit=1)[0]


def categories_text(places_json):
    """The text of catalog/categories.json. The words that name each searchable place preset,
    in every language its sources have, and the groups that gather presets under one word ("food").

    Presets are a list, so groups, names and titles point at them by index. Each has its category
    and the tags that set it apart within it: `amenity restaurant` and `cuisine=thai`. Only names and
    group words are searched, every language in one map: terms and aliases reach wider
    ("coffee" is a restaurant term), so `map_words` picks those that count. Asides are what stands beside a
    search ("near me"), ands the words for the sign & and endings how each language makes plurals. Languages lists the languages each
    searched word is from, so a kind word leads only where it is said. Titles keep each preset's name per language as written, for
    answers that name a kind of place in the language asked. A regional name (en-AU "Pharmacy" for a chemist) is kept
    apart, so the language's own name outranks it. Words keep case folded only; og
    normalizes them as it normalizes search text when it loads them.
    Returns the text, the presets with no English word, and a coverage report."""
    presets = {pid: p for pid, p in json.loads(places_json)["presets"].items() if counted(p)}
    words = load_snapshot("id-tagging-schema-words")
    groups_snapshot = load_snapshot("organicmaps")
    lock = load_lock()
    if words is None or groups_snapshot is None:
        raise SystemExit("no category snapshots; run `update id-tagging-schema-words` and `update organicmaps` first")
    if words["version"] != lock["id-tagging-schema"]["version"]:
        raise SystemExit(f"id-tagging-schema-words is {words['version']}, presets are "
                         f"{lock['id-tagging-schema']['version']}; run `update id-tagging-schema-words`")
    rows = words["presets"]
    order = sorted(presets)
    index = {pid: i for i, pid in enumerate(order)}

    def names(pid):
        return {lang: [fold(w[0])] for lang, w in rows.get(pid, {}).get("words", {}).items() if w[0]}

    groups = {}
    member = {pid: [] for pid in order}

    def join(group, pid, group_words):
        if group_words and pid in member:
            groups.setdefault(group, group_words)
            if group not in member[pid]:
                member[pid].append(group)

    for pid in order:
        row = rows.get(pid, {})
        for key in sorted((set(presets[pid]["tags"]) | set(row.get("add_tags", {}))) - set(UNGROUPED_KEYS)):
            join(f"key:{key}", pid, names(key))
        for field in row.get("fields", []):
            join(f"field:{field}", pid, {lang: [fold(label)] for lang, label in words["field_labels"][field].items()})
    by_tag = {}
    for pid in order:
        by_tag.setdefault(category_tag(pid, presets[pid]["tags"]), []).append(pid)
    for name, group in groups_snapshot["groups"].items():
        group_words = {lang: [map_word(w) for w in ws if not w.startswith(EMOJI_CODE)]
                       for lang, ws in group["words"].items()}
        group_words = {lang: ws for lang, ws in group_words.items() if ws}
        for kind in group["types"]:
            parts = kind.split("-")
            # A type below a value maps only to the preset of that exact path; its parent's
            # presets would claim more than the type means.
            targets = by_tag.get(" ".join(parts), []) if len(parts) <= 2 else [p for p in ["/".join(parts)] if p in member]
            for pid in targets:
                join(f"group:{name}", pid, group_words)
    group_order = sorted(groups)
    group_index = {g: i for i, g in enumerate(group_order)}

    by_lang = {"names": {}, "terms": {}}
    for pid in order:
        for lang, ws in rows.get(pid, {}).get("words", {}).items():
            for kind, w in [("names", ws[0])] + [("terms", t) for t in ws[1:]]:
                if w:
                    targets = by_lang[kind].setdefault(lang, {}).setdefault(fold(w), [])
                    if index[pid] not in targets:
                        targets.append(index[pid])
    no_english = [pid for pid in order if not rows.get(pid, {}).get("words", {}).get("en")]

    preset_lines = [line([pid, category_tag(pid, presets[pid]["tags"]),
                          sorted(group_index[g] for g in member[pid]), kind_tags(pid, presets[pid]["tags"])]) for pid in order]
    def merged_group(by_language):
        # A word some language types short keeps the fewest letters any gives it.
        least = {}
        for ws in by_language.values():
            for w in ws:
                word, chars = (w[0], w[1]) if isinstance(w, list) else (w, None)
                known = least.get(word)
                if word not in least or (chars is not None and (known is None or chars < known)):
                    least[word] = chars
        return [[w, n] if n is not None else w for w, n in sorted(least.items())]

    group_lines = [line([g, merged_group(groups[g])]) for g in group_order]
    names = by_lang["names"]
    def regional(lang):
        return "-" in lang and lang.split("-", 1)[0] in names
    def merged_names(keep):
        merged = {}
        for lang in names:
            if keep(lang):
                for word, targets in names[lang].items():
                    merged.setdefault(word, set()).update(targets)
        return ",\n".join(f"{json.dumps(w, ensure_ascii=False)}:{line(sorted(t))}" for w, t in sorted(merged.items()))

    said = {}
    for lang, ws in names.items():
        for word in ws:
            said.setdefault(word, set()).add(base_language(lang))
    for g in group_order:
        for lang, ws in groups[g].items():
            for w in ws:
                said.setdefault(w[0] if isinstance(w, list) else w, set()).add(base_language(lang))
    language_lines = ",\n".join(f"{json.dumps(w, ensure_ascii=False)}:{line(sorted(langs))}"
                                 for w, langs in sorted(said.items()))

    # The name of each preset in each language as it is written, for answers that title
    # a kind of place in the language asked.
    title_lines = [line({lang: ws[0] for lang, ws in sorted(rows.get(pid, {}).get("words", {}).items()) if ws[0]})
                   for pid in order]

    with open(CURATION, "rb") as f:
        never = tomllib.load(f)["sought"]["never"]["words"]
    more = map_words(index, rows, load_snapshot("organicmaps-types")["types"], never)
    more = {at: "|".join(pids) for at, pids in more.items()}
    named = {(fold(ws[0]), base_language(lang)) for by in rows.values() for lang, ws in by.get("words", {}).items() if ws[0]}
    with open(SOUGHT, encoding="utf-8") as f:
        text = f.read()
    more |= cuisine_words(load_snapshot("organicmaps-cuisines")["cuisines"], text, more.keys() | named)
    kind_lines, sought = sought_lines(text, presets, index, more)

    with open(ASIDES, encoding="utf-8") as f:
        asides = aside_words(f.read(), load_snapshot("organicmaps-strings")["strings"])
    ands = {}
    for lang, joining in load_snapshot("cldr-and")["and"].items():
        for word in joining:
            ands.setdefault(fold(word), []).append(lang)

    with open(CURATION, "rb") as f:
        endings = load_snapshot("wikidata-endings")["endings"] | tomllib.load(f)["endings"]
    spoken = {base_language(lang) for lang in names}
    endings = {lang: changes for lang, changes in sorted(endings.items()) if lang in spoken}

    pins = {"id-tagging-schema": words["version"], "category-groups": groups_snapshot["commit"][:12]}
    text = ('{"schema":5,\n"pins":' + line(pins)
            + ',\n"presets":[\n' + ",\n".join(preset_lines)
            + '\n],\n"kinds":[\n' + ",\n".join(kind_lines)
            + '\n],\n"sought":{\n' + ",\n".join(sought)
            + '\n},\n"asides":{\n' + ",\n".join(f"{json.dumps(w, ensure_ascii=False)}:{line(says)}" for w, says in asides.items())
            + '\n},\n"ands":{\n' + ",\n".join(f"{json.dumps(w, ensure_ascii=False)}:{line(sorted(langs))}" for w, langs in sorted(ands.items()))
            + '\n},\n"endings":{\n' + ",\n".join(f"{json.dumps(lang)}:{line(changes)}" for lang, changes in endings.items())
            + '\n},\n"groups":[\n' + ",\n".join(group_lines)
            + '\n],\n"names":{\n' + merged_names(lambda lang: not regional(lang))
            + '\n},\n"regional":{\n' + merged_names(regional)
            + '\n},\n"languages":{\n' + language_lines
            + '\n},\n"titles":[\n' + ",\n".join(title_lines) + "\n]}\n")

    def with_words(lang):
        return sum(1 for pid in order if rows.get(pid, {}).get("words", {}).get(lang))

    def with_name(lang):
        return sum(1 for pid in order if (rows.get(pid, {}).get("words", {}).get(lang) or [None])[0])

    grouped = sum(1 for pid in order if member[pid])
    languages = len(set(by_lang["names"]) | set(by_lang["terms"]))
    report = [f"categories: {len(order)} searchable presets, {len(groups)} groups, {languages} languages",
              f"  words in en {with_words('en')}, nl {with_words('nl')}, de {with_words('de')}, fr {with_words('fr')}",
              f"  a name in en {with_name('en')}, nl {with_name('nl')}, de {with_name('de')}, fr {with_name('fr')}",
              f"  {len(order) - grouped} presets in no group, {len(sought)} words for what people look for"]
    return text, no_english, report


def cmd_generate(_):
    text, unresolved = generate_text()
    if unresolved:
        print_unresolved(unresolved)
        return 1
    write(REGIONS, text)
    log(f"wrote {os.path.relpath(REGIONS, ROOT)}: {len(text.encode('utf-8'))} bytes")
    licences = licences_text()
    write(LICENCES, licences)
    log(f"wrote {os.path.relpath(LICENCES, ROOT)}: {len(licences.encode('utf-8'))} bytes")
    places = places_text()
    write(PLACES, places)
    log(f"wrote {os.path.relpath(PLACES, ROOT)}: {len(places.encode('utf-8'))} bytes")
    categories, no_english, report = categories_text(places)
    log("\n".join(report))
    if no_english:
        log(f"{len(no_english)} searchable presets have no English word: {', '.join(no_english)}")
        return 1
    write(CATEGORIES, categories)
    log(f"wrote {os.path.relpath(CATEGORIES, ROOT)}: {len(categories.encode('utf-8'))} bytes")
    return 0


def cmd_check(_):
    failed = False
    lock = load_lock()
    for name, rel in SNAPSHOTS.items():
        path = os.path.join(CATALOG, rel)
        pinned = lock.get(name, {}).get("sha256")
        actual = sha256(read_bytes(path)) if os.path.exists(path) else None
        if pinned != actual:
            log(f"{rel}: sha256 {actual} does not match the lock ({pinned})")
            failed = True
    text, unresolved = generate_text()
    if unresolved:
        print_unresolved(unresolved)
        failed = True
    current = read_bytes(REGIONS).decode("utf-8") if os.path.exists(REGIONS) else None
    if current != text:
        log("catalog/regions.json is not what `generate` produces; run it and commit the result")
        failed = True
    places = places_text()
    categories, no_english, report = categories_text(places)
    log("\n".join(report))
    if no_english:
        log(f"{len(no_english)} searchable presets have no English word: {', '.join(no_english)}; "
            "run `update id-tagging-schema-words` if they are new places")
        failed = True
    for path, text in ((LICENCES, licences_text()), (PLACES, places), (CATEGORIES, categories)):
        current = read_bytes(path).decode("utf-8") if os.path.exists(path) else None
        if current != text:
            log(f"{os.path.relpath(path, ROOT)} is not what `generate` produces; run it and commit the result")
            failed = True
    if not failed:
        log("catalog is up to date")
    return 1 if failed else 0


# --- Update command and review report -----------------------------------

def review(before, after):
    """What changed between two catalogs, for a person to read before committing."""
    old = {r["id"]: r for r in json.loads(before)["regions"]} if before else {}
    new = {r["id"]: r for r in json.loads(after)["regions"]}
    added, removed = sorted(set(new) - set(old)), sorted(set(old) - set(new))
    lines = []
    if added:
        lines.append(f"added ({len(added)}): " + ", ".join(added))
    if removed:
        lines.append(f"removed ({len(removed)}): " + ", ".join(removed))
    for rid in sorted(set(old) & set(new)):
        a, b = old[rid], new[rid]
        if a["name"] != b["name"]:
            lines.append(f"renamed {rid}: {a['name']!r} -> {b['name']!r}")
        if a["osm"]["url"] != b["osm"]["url"]:
            lines.append(f"moved {rid}: {a['osm']['url']} -> {b['osm']['url']}")
        if a["osm"]["bytes"] and abs(b["osm"]["bytes"] - a["osm"]["bytes"]) / a["osm"]["bytes"] > SIZE_CHANGE:
            lines.append(f"osm size {rid}: {a['osm']['bytes']} -> {b['osm']['bytes']} bytes")
    return lines or ["no region changes"]


def cmd_update(args):
    lock = load_lock()
    started = time.time()
    steps = {"geofabrik": update_geofabrik, "openaddresses": update_openaddresses,
             "overture": update_overture, "id-tagging-schema": update_id_tagging_schema,
             "id-tagging-schema-words": update_id_tagging_schema_words, "organicmaps": update_organicmaps,
             "cldr": update_cldr, "wikidata": update_wikidata}
    names = list(steps) if args.source == "all" else [args.source]
    # Words follow the presets snapshot's version, so a new version brings its words.
    if args.source == "id-tagging-schema":
        names.append("id-tagging-schema-words")
    for name in names:
        step = time.time()
        steps[name](lock)
        save_lock(lock)
        log(f"{name}: pinned in {time.time() - step:.0f}s")
    before = read_bytes(REGIONS).decode("utf-8") if os.path.exists(REGIONS) else None
    text, unresolved = generate_text()
    print("\n".join(review(before, text)))
    if unresolved:
        print_unresolved(unresolved)
        log("catalog/regions.json left as it was")
        return 1
    write(REGIONS, text)
    write(LICENCES, licences_text())
    places = places_text()
    write(PLACES, places)
    categories, no_english, report = categories_text(places)
    log("\n".join(report))
    if no_english:
        log(f"{len(no_english)} searchable presets have no English word: {', '.join(no_english)}")
        return 1
    write(CATEGORIES, categories)
    log(f"wrote catalog/regions.json: {len(text.encode('utf-8'))} bytes in {time.time() - started:.0f}s")
    return 0


def moved_links(pinned, live):
    """Lines for the regions whose link moved, appeared or went away between
    two ids-to-link maps. Sizes change every day, so only links are compared."""
    return [f"{rid}: {pinned.get(rid, 'not pinned')} -> {live.get(rid, 'gone')}"
            for rid in sorted(set(pinned) | set(live)) if pinned.get(rid) != live.get(rid)]


def cmd_moved(_):
    """Regions whose link moved, appeared or went away upstream since the pin."""
    pinned = {r["id"]: r["pbf"] for r in load_snapshot("geofabrik")["regions"]}
    live = {f["properties"]["id"]: f["properties"]["urls"]["pbf"] for f in get_json(GEOFABRIK_INDEX)["features"]}
    for line in moved_links(pinned, live):
        print(line)
    return 0


def main():
    p = argparse.ArgumentParser(description=__doc__.splitlines()[0])
    sub = p.add_subparsers(dest="command", required=True)
    up = sub.add_parser("update", help="fetch an upstream, pin it and regenerate")
    up.add_argument("source", choices=["geofabrik", "openaddresses", "overture", "id-tagging-schema",
                                       "id-tagging-schema-words", "organicmaps", "cldr", "wikidata", "all"])
    up.set_defaults(run=cmd_update)
    sub.add_parser("generate", help="build regions.json, licences.json, places.json and categories.json from the pinned snapshots").set_defaults(run=cmd_generate)
    sub.add_parser("check", help="fail if a generated file or a snapshot drifted").set_defaults(run=cmd_check)
    sub.add_parser("moved", help="list Geofabrik links that moved since the pin").set_defaults(run=cmd_moved)
    a = p.parse_args()
    sys.exit(a.run(a))


if __name__ == "__main__":
    main()

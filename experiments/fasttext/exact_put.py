"""Entry helper for data/words_exact.tsv. It only copies what was typed by hand and checks it.

Input, on stdin: a line `# kind`, then lines `presets = en word, word | en-IN word | ...`.
Presets are the short names below, those of put_things.py, or full preset ids; `none` when no preset fits.
Every word must stand in data/words.tsv under that kind, language and country.
"""
import sys
from pathlib import Path

import put_things as put

W = "amenity/place_of_worship"
L = "leisure"
put.SHORT |= {
    "hindu": f"{W}/hindu", "buddhist": f"{W}/buddhist", "jewish": f"{W}/jewish", "sikh": f"{W}/sikh", "shinto": f"{W}/shinto", "taoist": f"{W}/taoist",
    "muslim": f"{W}/muslim", "tomb": "historic/tomb", "court": "amenity/courthouse", "gov": "office/government", "tax": "office/government/tax",
    "registry": "office/government/register_office", "jobs": "office/employment_agency", "monument": "historic/monument", "memorial": "historic/memorial",
    "statue": "tourism/artwork/statue", "ruins": "historic/ruins", "dig": "historic/archaeological_site", "tower": "man_made/tower/observation",
    "anytower": "man_made/tower", "tvtower": "man_made/tower/communication", "lighthouse": "man_made/lighthouse", "info": "tourism/information/office",
    "visitor": "tourism/information/visitor_centre", "lake": "natural/water/lake", "river": "natural/water/river", "reservoir": "natural/water/reservoir",
    "pond": "natural/water/pond", "stream": "natural/water/stream", "canal": "natural/water/canal", "spring": "natural/spring", "volcano": "natural/volcano",
    "cave": "natural/cave_entrance", "pass": "natural/saddle", "valley": "natural/valley", "glacier": "natural/glacier", "hut": "tourism/alpine_hut",
    "cablecar": "public_transport/station_aerialway", "centre": f"{L}/sports_centre", "hall": f"{L}/sports_hall", "hostel": "tourism/hostel",
    "caravan": "tourism/caravan_site", "apartment": "tourism/apartment", "chalet": "tourism/chalet", "motel": "tourism/motel", "bookable": "tourism/hotel",
    "palace": "historic/castle/palace", "fort": "historic/fort", "fortress": "historic/castle/fortress", "manor": "historic/manor", "garden_": f"{L}/garden",
    "botanical": f"{L}/garden/botanical", "reserve": f"{L}/nature_reserve", "wood": "natural/wood", "pier": "man_made/pier", "quay": "man_made/quay",
    "marina": f"{L}/marina", "lightrail": "public_transport/station_light_rail", "rail": "railway/station", "halt": "railway/halt",
    "raihalt": "public_transport/station_train_halt", "tram": "public_transport/station_tram", "subway": "public_transport/station_subway",
    "ground": "landuse/recreation_ground", "pitch": f"{L}/pitch", "horsetrack": f"{L}/track/horse_racing", "cycletrack": f"{L}/track/cycling",
    "baseball": f"{L}/pitch/baseball", "rugby": f"{L}/pitch/rugby_union", "athletics": f"{L}/track/athletics", "crematorium": "amenity/crematorium",
    "funeralhall": "amenity/funeral_hall", "college": "amenity/college", "uni": "amenity/university", "dorm": "building/dormitory", "chemist": "shop/chemist",
    "busstop": "highway/bus_stop", "expo": "amenity/exhibition_centre", "ear": "amenity/doctors/otolaryngology", "bone": "amenity/doctors/orthopaedics",
    "inner": "amenity/doctors/internal", "midwife": "healthcare/midwife", "arts": "amenity/arts_centre", "arti": "shop/agrarian",
}


def main():
    table = Path(__file__).parent / "data/words.tsv"
    order = [tuple(line.split("\t")[:4]) for line in table.read_text(encoding="utf-8").splitlines()[1:]]
    known, chosen, bad, kind = set(order), {}, [], ""
    for line in sys.stdin.read().splitlines():
        if line.startswith("# "):
            kind = line[2:].strip()
            continue
        if not line.strip():
            continue
        cell, _, rest = line.partition(" = ")
        try:
            presets = put.places(cell.strip())
        except ValueError as fault:
            bad.append(f"{kind}: {fault}")
            continue
        for group in rest.split(" | "):
            language, _, words = group.strip().partition(" ")
            land = ""
            if language[-3:-2] == "-" and language[-2:].isupper():
                language, land = language[:-3], language[-2:]
            for word in words.split(", "):
                keys = [k for k in ((kind, language, land, word.strip()), (kind, language, "*", word.strip())) if k in known]
                if not keys:
                    bad.append(f"{kind}: not in words.tsv: {language} {land} {word!r}")
                elif chosen.setdefault(keys[0], presets) != presets:
                    bad.append(f"{kind}: twice: {language} {word!r}: {chosen[keys[0]]} and {presets}")
    rows = ["\t".join([*key, chosen[key]]) for key in dict.fromkeys(order) if key in chosen]
    (table.parent / "words_exact.tsv").write_text("\n".join(["kind\tlanguage\tcountry\tword\tpresets", *rows]) + "\n", encoding="utf-8")
    print(*bad, f"{len(rows)} rows, {len(bad)} faults", sep="\n")


if __name__ == "__main__":
    missing = {name: preset for name, preset in put.SHORT.items() if preset not in put.PRESETS}
    if missing:
        sys.exit(f"not in the catalog: {missing}")
    main()

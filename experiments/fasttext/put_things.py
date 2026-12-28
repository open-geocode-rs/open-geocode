"""Add hand-written lines about things people want. Only the country, language and `sure`
columns are filled in, and the short names below are written out as og preset ids.

    python3 put_things.py data/test_things.tsv <<'E'
    @VN vi
    bánh m	OO	banh mi	ffsand viet	bánh mì
    @TR tr
    Pastane Sok	SS	none	none	Pastane Sokak

Cells: query, labels (may be left out when every word is O), thing, where it is sold (best first), the whole text or `=`, and `n` when unsure.

For data/things.tsv and data/needs.tsv a line `# thing | where it is sold | cuisine | note` opens a thing, and the lines below it
hold its names: `en banh mi, bahn mi | vi bánh mì | es-MX torta`. `es-MX` is a word of one country; `en` of all.
A place in brackets after a word stands instead of the thing's own: `en-GB chips [fffish]`.
"""
import json
import sys
from pathlib import Path

from shared import UNNAMED

HERE = Path(__file__).resolve().parent
R, F, S, C, L = "amenity/restaurant", "amenity/fast_food", "shop", "craft", "leisure"
SHORT = {
    "rest": R, "viet": f"{R}/vietnamese", "thai": f"{R}/thai", "chin": f"{R}/chinese", "jap": f"{R}/japanese", "kor": f"{R}/korean",
    "ind": f"{R}/indian", "ital": f"{R}/italian", "mex": f"{R}/mexican", "french": f"{R}/french", "greek": f"{R}/greek", "turk": f"{R}/turkish",
    "georg": f"{R}/georgian", "germ": f"{R}/german", "span": f"{R}/spanish", "amer": f"{R}/american", "asian": f"{R}/asian", "ukr": f"{R}/ukrainian",
    "sushi": f"{R}/sushi", "ramen": f"{R}/ramen", "noodle": f"{R}/noodle", "hotpot": f"{R}/hotpot", "seafood": f"{R}/seafood", "steak": f"{R}/steakhouse",
    "bbq": f"{R}/barbecue", "pizza": f"{R}/pizza",
    "ff": F, "ffburger": f"{F}/burger", "ffchicken": f"{F}/chicken", "ffchin": f"{F}/chinese", "ffdonut": f"{F}/donut", "fffish": f"{F}/fish_and_chips",
    "ffhot": f"{F}/hot_dog", "ffice": f"{F}/ice_cream", "ffind": f"{F}/indian", "ffjuice": f"{F}/juice", "ffkebab": f"{F}/kebab", "ffmex": f"{F}/mexican",
    "ffpizza": f"{F}/pizza", "ffsand": f"{F}/sandwich", "ffsushi": f"{F}/sushi", "ffwings": f"{F}/wings", "ffbagel": f"{F}/bagel", "canteen": f"{F}/cafeteria",
    "cafe": "amenity/cafe", "bubble": "amenity/cafe/bubble_tea", "coffee": "amenity/cafe/coffee_shop", "teahouse": "amenity/cafe/teahouse",
    "bar": "amenity/bar", "pub": "amenity/pub", "irish": "amenity/pub/irish", "micro": "amenity/pub/microbrewery", "biergarten": "amenity/biergarten",
    "club": "amenity/nightclub", "hookah": "amenity/hookah_lounge", "foodcourt": "amenity/food_court", "marketplace": "amenity/marketplace",
    "ice": "amenity/ice_cream", "froyo": "amenity/ice_cream/frozen_yogurt",
    "winery": f"{C}/winery", "brewery": f"{C}/brewery", "distillery": f"{C}/distillery", "caterer": f"{C}/caterer",
    "fishshop": f"{S}/seafood", "super": f"{S}/supermarket", "orgsuper": f"{S}/supermarket/organic", "conv": f"{S}/convenience", "bev": f"{S}/beverages",
    "beans": f"{S}/coffee", "health": f"{S}/health_food", "frozen": f"{S}/frozen_food", "baby": f"{S}/baby_goods", "mobile": f"{S}/mobile_phone",
    "mobacc": f"{S}/mobile_phone_accessories", "hw": f"{S}/hardware", "diy": f"{S}/doityourself", "copy": f"{S}/copyshop", "vape": f"{S}/e-cigarette",
    "workwear": f"{S}/clothes/workwear", "wedding": f"{S}/clothes/wedding", "suits": f"{S}/clothes/suits", "under": f"{S}/clothes/underwear",
    "clothes2": f"{S}/clothes/second_hand", "jewel": f"{S}/jewelry", "linen": f"{S}/household_linen", "dept": f"{S}/department_store", "variety": f"{S}/variety_store",
    "second": f"{S}/second_hand", "carparts": f"{S}/car_parts", "carshop": f"{S}/car", "usedcar": f"{S}/car/second_hand", "carrepair": f"{S}/car_repair",
    "travel": f"{S}/travel_agency", "garden": f"{S}/garden_centre", "instrument": f"{S}/musical_instrument", "moto": f"{S}/motorcycle", "motorep": f"{S}/motorcycle_repair",
    "hair": f"{S}/hairdresser", "barber": f"{S}/hairdresser/barber", "nails": f"{S}/beauty/nails", "tanning": f"{S}/beauty/tanning", "selfwash": f"{S}/laundry/self_service",
    "dry": f"{S}/dry_cleaning", "shoerep": f"{S}/shoe_repair", "key": f"{C}/key_cutter", "groom": f"{S}/pet_grooming", "accessories": f"{S}/fashion_accessories",
    "photog": f"{C}/photographer", "phonerep": f"{C}/electronics_repair", "plumber": f"{C}/plumber", "electrician": f"{C}/electrician", "carpenter": f"{C}/carpenter",
    "dressmaker": f"{C}/dressmaker", "upholsterer": f"{C}/upholsterer", "watchmaker": f"{C}/watchmaker", "clockmaker": f"{C}/clockmaker", "welder": f"{C}/metal_construction",
    "booth": "amenity/photo_booth", "money": "amenity/money_transfer", "bdc": "amenity/bureau_de_change", "bank": "amenity/bank", "post": "amenity/post_office",
    "parcel": "amenity/parcel_locker", "postshop": f"{S}/outpost", "pharm": "amenity/pharmacy", "clinic": "amenity/clinic", "doctor": "amenity/doctors", "gp": "amenity/doctors/general",
    "kiddoc": "amenity/doctors/paediatrics", "eyedoc": "amenity/doctors/ophthalmology", "skindoc": "amenity/doctors/dermatology", "gyn": "amenity/doctors/gynaecology", "xray": "amenity/doctors/radiology",
    "dentist": "amenity/dentist", "braces": "healthcare/dentist/orthodontics", "hosp": "amenity/hospital", "vet": "amenity/veterinary", "lab": "healthcare/laboratory",
    "sample": "healthcare/sample_collection", "blood": "healthcare/blood_donation", "physio": "healthcare/physiotherapist", "acu": "healthcare/alternative/acupuncture",
    "tcm": "healthcare/alternative/traditional_chinese_medicine", "ayur": "healthcare/alternative/ayurveda", "psych": "healthcare/psychotherapist", "medsupply": f"{S}/medical_supply",
    "carwash": "amenity/car_wash", "inspect": "amenity/vehicle_inspection", "driving": "amenity/driving_school", "carrent": "amenity/car_rental", "bikerent": "amenity/bicycle_rental",
    "motorent": "amenity/motorcycle_rental", "boatrent": "amenity/boat_rental", "bikerep": "amenity/bicycle_repair_station", "air": "amenity/compressed_air", "fuel": "amenity/fuel",
    "charging": "amenity/charging_station", "parking": "amenity/parking", "locker": "amenity/luggage_locker", "library": "amenity/library", "net": "amenity/internet_cafe",
    "cowork": "amenity/coworking_space", "notary": "office/notary", "lawyer": "office/lawyer", "translator": "office/translator", "estate": "office/estate_agent", "insurance": "office/insurance",
    "townhall": "amenity/townhall", "embassy": "amenity/embassy", "police": "amenity/police", "foodbank": "amenity/social_facility/food_bank", "shower": "amenity/shower",
    "language": "amenity/language_school", "musicschool": "amenity/music_school", "dancing": "amenity/dancing_school", "dojo": "amenity/dojo", "tutor": "amenity/prep_school",
    "recycling": "amenity/recycling_centre", "tap": "man_made/water_tap", "events": "amenity/events_venue", "childcare": "amenity/childcare", "nursery": "amenity/kindergarten",
    "pool": f"{L}/swimming_pool", "swim": f"{L}/sports_centre/swimming", "swimarea": f"{L}/swimming_area", "waterpark": f"{L}/water_park", "bowling": f"{L}/bowling_alley",
    "climbing": f"{L}/sports_centre/climbing", "ropes": f"{L}/sports_centre/climbing_adventure", "karaoke": "amenity/karaoke_box", "yoga": f"{L}/fitness_centre/yoga", "fitness": f"{L}/fitness_centre",
    "sports": f"{L}/sports_centre", "sportshop": f"{S}/sports", "golf": f"{L}/golf_course", "minigolf": f"{L}/miniature_golf", "rink": f"{L}/ice_rink", "escape": f"{L}/escape_game",
    "arcade": f"{L}/amusement_arcade", "cinema": "amenity/cinema", "theatre": "amenity/theatre", "tennis": f"{L}/pitch/tennis", "padel": f"{L}/pitch/padel", "soccer": f"{L}/pitch/soccer",
    "futsal": f"{L}/pitch/futsal", "basketball": f"{L}/pitch/basketball", "badminton": f"{L}/pitch/badminton", "cricket": f"{L}/pitch/cricket", "volley": f"{L}/pitch/volleyball",
    "skatepark": f"{L}/pitch/skateboard", "pingpong": f"{L}/pitch/table_tennis", "horse": f"{L}/horse_riding", "races": f"{L}/sports_centre/horse_racing", "dive": "amenity/dive_centre",
    "scuba": f"{S}/scuba_diving", "watersports": f"{S}/water_sports", "karting": f"{L}/sports_centre/karting", "paintball": f"{L}/pitch/paintball", "trampoline": f"{L}/trampoline_park",
    "dancehall": f"{L}/dance", "sauna": f"{L}/sauna", "bath": "amenity/public_bath", "playground": f"{L}/playground", "indoorplay": f"{L}/indoor_play", "aquarium": "tourism/aquarium",
    "zoo": "tourism/zoo", "petting": "tourism/zoo/petting", "safari": "tourism/zoo/safari", "beach": "natural/beach", "casino": "amenity/casino", "museum": "tourism/museum", "themepark": "tourism/theme_park",
    "viewpoint": "tourism/viewpoint", "ski": "landuse/winter_sports", "park": f"{L}/park", "dogpark": f"{L}/dog_park", "fishspot": f"{L}/fishing", "gallery": "tourism/gallery",
    "shooting": f"{L}/sports_centre/shooting", "gun": f"{S}/weapons", "studio": "amenity/studio/audio", "camp": "tourism/camp_site", "bbqspot": "tourism/picnic_site", "pubs": "amenity/pub",
    "lock": f"{S}/locksmith", "hotel": "tourism/hotel", "resort": f"{L}/resort", "guesthouse": "tourism/guest_house", "winemaker": f"{C}/winery",
    "consulate": "office/diplomatic/consulate", "registry": "office/government/register_office", "gov": "office/government", "taxoffice": "office/government/tax", "court": "amenity/courthouse",
    "accountant": "office/accountant", "jobs": "office/employment_agency", "charityoffice": "office/charity", "community": "amenity/community_centre", "youth": "amenity/community_centre/youth_centre",
    "family": "amenity/community_centre/family_centre", "socialhelp": "amenity/social_facility", "homeless": "amenity/social_facility/homeless_shelter", "nursing": "amenity/social_facility/nursing_home",
    "fire": "amenity/fire_station", "ambulance": "emergency/ambulance_station", "givebox": "amenity/give_box", "bookcase": "amenity/public_bookcase", "container": "amenity/recycling_container",
    "worship": "amenity/place_of_worship", "church": "amenity/place_of_worship/christian", "mosque": "amenity/place_of_worship/muslim", "synagogue": "amenity/place_of_worship/jewish",
    "hindu": "amenity/place_of_worship/hindu", "buddhist": "amenity/place_of_worship/buddhist", "shinto": "amenity/place_of_worship/shinto", "sikh": "amenity/place_of_worship/sikh",
    "cemetery": "landuse/cemetery", "crematorium": "amenity/crematorium", "funeralhall": "amenity/funeral_hall", "animalshelter": "amenity/animal_shelter", "boarding": "amenity/animal_boarding",
    "hostel": "tourism/hostel", "motel": "tourism/motel", "apartment": "tourism/apartment", "capsule": "tourism/hotel", "lovehotel": "amenity/love_hotel", "caravan": "tourism/caravan_site",
    "reserve": f"{L}/nature_reserve", "garden_": f"{L}/garden", "planetarium": "amenity/planetarium", "arts": "amenity/arts_centre", "stadium": f"{L}/stadium", "sportshall": f"{L}/sports_hall",
    "attraction": "tourism/attraction", "info": "tourism/information/office", "hut": "tourism/alpine_hut", "trainstation": "railway/station", "busstation": "amenity/bus_station", "airport": "aeroway/aerodrome",
    "ferryport": "amenity/ferry_terminal", "phonecharge": "amenity/device_charging_station", "ear": "amenity/doctors/otolaryngology", "bone": "amenity/doctors/orthopaedics", "heart": "amenity/doctors/cardiology",
    "stomach": "amenity/doctors/gastroenterology", "podiatry": "healthcare/podiatrist", "chiro": "healthcare/alternative/chiropractic", "osteo": "healthcare/alternative/osteopathy", "midwife": "healthcare/midwife",
    "counsel": "healthcare/counselling", "psychiatrist": "amenity/doctors/psychiatrist", "allergy": "amenity/doctors/allergology", "running": f"{L}/track/running", "gym": f"{L}/fitness_centre", "outgym": f"{L}/fitness_station",
    "roofer": f"{C}/roofer", "glazier": f"{C}/glaziery", "painter": f"{C}/painter", "hvac": f"{C}/hvac", "cleaning": f"{C}/cleaning", "sweeper": f"{C}/chimney_sweeper", "gardener": f"{C}/gardener",
    "comprep": f"{C}/electronics_repair", "payment": "amenity/payment_centre", "lender": f"{S}/money_lender", "newsagent": f"{S}/newsagent", "costume": f"{S}/party", "hall": "amenity/community_centre/community_hall",
    "carsharing": "amenity/car_sharing", "carpool": "amenity/car_pooling", "pr": "amenity/parking/park_ride", "mototaxi": "amenity/taxi/motorcycle_taxi", "spring": "natural/spring", "wood": "natural/wood", "rentshop": f"{S}/rental",
    "pawn": f"{S}/pawnbroker", "goldbuyer": f"{S}/gold_buyer", "marriageoffice": "office/government/register_office", "tradeunion": "office/union", "waterpoint": "man_made/water_tap", "expo": "amenity/exhibition_centre",
    "funeral": f"{S}/funeral_directors", "clothes": f"{S}/clothes", "handicraft": f"{C}/handicraft", "taxi": "amenity/taxi", "auto": "amenity/taxi/auto_rickshaw", "movers": "office/moving_company",
}
# Every plain `shop` and `craft` preset may also be written by its last word: bakery, florist, tyres.
PRESETS = [p[0] for p in json.loads((HERE.parent.parent / "catalog/categories.json").read_text(encoding="utf-8"))["presets"]]
SHORT |= dict(zip("toilets drink waterfill atm postbox grill bins defib table".split(), UNNAMED))
for preset in PRESETS:
    if preset.startswith("shop/") and preset.count("/") == 1:
        SHORT.setdefault(preset[5:], preset)
wrong = {name: preset for name, preset in SHORT.items() if preset not in PRESETS + UNNAMED}


def places(cell):
    if cell == "none":
        return "none"
    names = cell.split()
    unknown = [n for n in names if n not in SHORT and n not in PRESETS + UNNAMED]
    if unknown or not names or len(set(names)) != len(names):
        raise ValueError(f"no place called {unknown or names}")
    return "|".join(SHORT.get(n, n) for n in names)


def main():
    if wrong:
        sys.exit(f"not in the catalog: {wrong}")
    path = Path(sys.argv[1])
    words = path.name in ("things.tsv", "needs.tsv")
    head = "thing\tlanguage\tcountry\tword\tsold_at\tcuisine\tnote" if words else "country\tlanguage\tquery\tlabels\tthing\tsold_at\tmeant\tsure"
    path.parent.mkdir(parents=True, exist_ok=True)
    if not path.exists():
        path.write_text(head + "\n", encoding="utf-8")
    good, bad = [], []
    for number, line in enumerate(sys.stdin.read().splitlines(), 1):
        if not line.strip():
            continue
        if line.startswith("@"):
            a, b = line[1:].split()
            continue
        if words:
            try:
                if line.startswith("# "):
                    thing, sold, cuisine, note = [*(c.strip().removeprefix("-") for c in line[2:].split("|")), "", ""][:4]
                    places(sold)
                    continue
                for group in line.split(" | "):
                    language, names = group.strip().split(" ", 1)
                    language, _, land = language.rpartition("-") if language[-3:-2] == "-" and language[-2:].isupper() else (language, "", "")
                    for name in names.split(", "):
                        name, _, own = name.strip().removesuffix("]").partition(" [")
                        good.append("\t".join([thing, language, land, name, places(own or sold), cuisine.replace(";", "|"), note]))
            except ValueError as fault:
                bad.append(f"{number}: {fault}: {line!r}")
            continue
        cells = line.split("\t")
        try:
            if len(cells) < 2 or not cells[1] or set(cells[1]) - set("HUSLRPCO-"):
                cells.insert(1, "O" * len(cells[0].split(" ")))  # no labels given: every word is part of the thing
            query, labels, thing, sold, meant, *sure = cells
            if len(query.split(" ")) != len(labels) and labels != "-":
                raise ValueError(f"{len(query.split(' '))} words, labels {labels}")
            if (thing == "none") != (sold == "none") or sure not in ([], ["n"]) or meant == query:
                raise ValueError("none, sure or meant")
            good.append("\t".join([a, b, query, labels, thing, places(sold), meant, "n" if sure else "y"]))
        except ValueError as fault:
            bad.append(f"{number}: {fault}: {line!r}")
    with path.open("a", encoding="utf-8") as file:
        file.writelines(line + "\n" for line in good)
    if bad:
        print("left out, write these again:", *bad, sep="\n")
    print(f"{path}: +{len(good)}, {sum(1 for _ in path.open(encoding='utf-8')) - 1} in all")


if __name__ == "__main__":
    main()

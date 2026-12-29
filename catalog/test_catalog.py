"""Offline tests for the parts of catalog.py that read Geofabrik's index."""

import json
import unittest

import catalog


def link(folder, name):
    return f"https://download.geofabrik.de/{folder}/{name}-latest.osm.pbf"


class IsoCodes(unittest.TestCase):
    def test_a_list_is_read_as_it_is(self):
        self.assertEqual(catalog.iso_codes(["HT", "DO"]), ["HT", "DO"])

    def test_codes_joined_by_commas_are_split(self):
        self.assertEqual(catalog.iso_codes("HT,DO"), ["HT", "DO"])

    def test_one_code_is_a_list_of_one(self):
        self.assertEqual(catalog.iso_codes("MC"), ["MC"])


class MapWords(unittest.TestCase):
    INDEX = {"amenity/toilets": 0, "amenity/cafe": 1, "amenity/restaurant": 2, "shop/bakery": 3}
    ROWS = {
        "amenity/toilets": {"words": {"en": ["Restroom", "Public Restroom", "head"], "en-AU": ["Toilets"], "en-CA": ["Washroom"]}},
        "amenity/cafe": {"words": {"en": ["Cafe", "coffee", "cafe bar"]}},
        "amenity/restaurant": {"words": {"en": [None, "coffee", "cafe bar"]}},
    }

    def words(self, types=None, never=None):
        return catalog.map_words(self.INDEX, self.ROWS, types or {}, never or {})

    def test_a_further_word_counts_only_where_it_holds_a_name_of_its_one_kind(self):
        self.assertNotIn(("head", "en"), self.words())
        self.assertNotIn(("coffee", "en"), self.words())
        self.assertEqual(self.words()[("public restroom", "en")], ["amenity/toilets"])

    def test_what_a_country_calls_a_kind_counts_for_its_language(self):
        self.assertEqual(self.words()[("washroom", "en")], ["amenity/toilets"])

    def test_a_word_of_organic_maps_counts_without_its_marks_and_a_name_is_left_out(self):
        types = {"amenity-toilets|toilets-yes": {"en": ["5restroom", "4Bathroom", "U+1F6BD"], "ja": ["トイレ"]}, "no-such": {"en": ["x"]}}
        found = self.words(types)
        self.assertEqual(found[("bathroom", "en")], ["amenity/toilets"])
        self.assertEqual(found[("トイレ", "ja")], ["amenity/toilets"])
        self.assertNotIn(("restroom", "en"), found)
        self.assertNotIn(("x", "en"), found)

    def test_a_word_people_type_for_something_else_is_left_out(self):
        types = {"shop-bakery": {"en": ["Bread", "Coffee"]}}
        found = self.words(types, {"en": ["coffee"]})
        self.assertIn(("bread", "en"), found)
        self.assertNotIn(("coffee", "en"), found)

    def test_the_types_of_a_block_share_its_words(self):
        text = "@food\nen:Food\n\n# a note\nshop-bakery|shop-pastry|@food\nen:3Bakery|Bread\n"
        self.assertEqual(catalog.category_types(text), {"shop-bakery|shop-pastry": {"en": ["3Bakery", "Bread"]}})


class Sought(unittest.TestCase):
    PRESETS = {
        "amenity/restaurant": {"tags": {"amenity": "restaurant"}},
        "amenity/restaurant/thai": {"tags": {"amenity": "restaurant", "cuisine": "thai"}},
        "shop/bakery": {"tags": {"shop": "bakery"}},
        "shop/pastry": {"tags": {"shop": "pastry"}},
    }
    INDEX = {pid: i for i, pid in enumerate(PRESETS)}

    def senses(self, *rows, more=()):
        lines = ["word\tlanguage\tcountry\tsteps\tsearches", *("\t".join((*row, "3")) for row in rows)]
        kinds, words = catalog.sought_lines("\n".join(lines) + "\n", self.PRESETS, self.INDEX, more)
        return [json.loads(kind)[0] for kind in kinds], json.loads("{" + ",".join(words) + "}")

    def test_steps_keep_their_order_and_the_kinds_of_one_stay_together(self):
        kinds, words = self.senses(("Cake", "en", "", "cuisine=cake > shop/bakery|shop/pastry"))
        self.assertEqual(kinds, ["cuisine cake"])
        self.assertEqual(words, {"cake": [[["en"], "", [[4], [2, 3]]]]})

    def test_a_preset_of_a_cuisine_is_found_by_the_cuisine_alone(self):
        kinds, words = self.senses(("tom yum", "en", "", "amenity/restaurant/thai"))
        self.assertEqual((kinds, words["tom yum"][0][2]), (["cuisine thai"], [[4]]))

    def test_the_same_sense_in_two_languages_is_one(self):
        rows = ("kebab", "en", "", "cuisine=kebab"), ("kebab", "fr", "", "cuisine=kebab"), ("kebab", "fr", "BE", "cuisine=thai")
        _, words = self.senses(*rows)
        self.assertEqual(words["kebab"], [[["en", "fr"], "", [[4]]], [["fr"], "BE", [[5]]]])

    def test_a_phrase_met_in_searches_outranks_a_word_of_map_makers(self):
        more = {("cake", "en"): "shop/pastry", ("torta", "it"): "shop/pastry"}
        _, words = self.senses(("cake", "en", "", "shop/bakery"), more=more)
        self.assertEqual(words, {"cake": [[["en"], "", [[2]]]], "torta": [[["it"], "", [[3]]]]})

    def test_a_dish_has_the_steps_of_real_searches_in_a_language_without_any(self):
        text = ("word\tlanguage\tcountry\tsteps\tsearches\n"
                "sushi\ten\t\tcuisine=sushi > cuisine=japanese\t9\nsushi bar\ten\t\tcuisine=sushi\t4\n")
        cuisines = {"sushi": {"ja": "寿司", "en": "Sushi", "ru": "Суши"}, "heuriger": {"sk": "Viecha (Heuriger)"},
                    "barbecue": {"pl": "Dania z grilla"}, "grill": {"pl": "Dania z grilla"}}
        self.assertEqual(catalog.cuisine_words(cuisines, text, {("суши", "ru")}), {
            ("寿司", "ja"): "cuisine=sushi > cuisine=japanese",
            ("dania z grilla", "pl"): "cuisine=barbecue|cuisine=grill",
        })

    def test_only_the_names_of_cuisines_are_read(self):
        text = "[type.cuisine.sushi]\nen = Sushi\nja = 寿司\n\n[type.shop]\nen = Shop\n"
        self.assertEqual(catalog.cuisine_names(text), {"sushi": {"en": "Sushi", "ja": "寿司"}})

    def test_an_unknown_preset_is_refused(self):
        with self.assertRaises(SystemExit):
            self.senses(("x", "en", "", "shop/nothing"))

    def test_a_note_where_a_tag_belongs_is_refused(self):
        for steps in ("cuisine= no such kind > shop/bakery", "cuisine=", "cuisine=two words", "shop/bakery|=thai"):
            with self.subTest(steps), self.assertRaises(SystemExit):
                self.senses(("x", "en", "", steps))


class BaseLanguage(unittest.TestCase):
    def test_a_region_or_variant_is_dropped(self):
        self.assertEqual(catalog.base_language("en-AU"), "en")
        self.assertEqual(catalog.base_language("be@tarask"), "be")
        self.assertEqual(catalog.base_language("zh_Hant"), "zh")

    def test_a_bare_language_is_kept(self):
        self.assertEqual(catalog.base_language("fi"), "fi")


class MovedLinks(unittest.TestCase):
    OLD = {
        "monaco": link("europe/monaco", "monaco"),
        "malta": link("europe/malta", "malta"),
        "sealand": link("europe/sealand", "sealand"),
    }
    NEW = {
        "monaco": link("europe/monaco", "monaco"),
        "malta": link("europe/islands/malta", "malta"),
        "ashmore-cartier": link("australia-oceania/ashmore-cartier", "ashmore-cartier"),
    }

    def test_exactly_the_moved_added_and_removed_regions_are_listed(self):
        self.assertEqual(
            catalog.moved_links(self.OLD, self.NEW),
            [
                f"ashmore-cartier: not pinned -> {self.NEW['ashmore-cartier']}",
                f"malta: {self.OLD['malta']} -> {self.NEW['malta']}",
                f"sealand: {self.OLD['sealand']} -> gone",
            ],
        )

    def test_nothing_is_listed_when_no_link_changed(self):
        self.assertEqual(catalog.moved_links(self.OLD, dict(self.OLD)), [])


class WordsBesideASearch(unittest.TestCase):
    HEADER = "phrase\tlanguage\tsays\tsearches\n"

    def test_the_texts_of_an_app_are_read_by_key_without_its_notes(self):
        text = "[[Group]]\n[near]\ntags = android\ncomment = a note\nen = Near me\npt-BR = Perto = aqui\n\n[other]\nen = No\n"
        self.assertEqual(catalog.app_strings(text, {"near": "here"}), {"near": {"en": "Near me", "pt-BR": "Perto = aqui"}})

    def test_a_text_the_app_no_longer_has_is_reported(self):
        with self.assertRaises(SystemExit):
            catalog.app_strings("[near]\nen = Near me\n", {"near": "here", "gone": "how"})

    def test_a_joining_word_is_what_stands_between_two_things(self):
        self.assertEqual(catalog.and_words(["{0} and {1}", "{0} & {1}", "{0}, {1}"]), ["and"])
        self.assertEqual(catalog.and_words(["{0} a(n) {1}"]), ["a", "an"])
        self.assertEqual(catalog.and_words(["{0}\u3068{1}"]), ["\u3068"])
        self.assertEqual(catalog.and_words(["{0} as well as {1}"]), [])

    def test_a_phrase_with_two_meanings_keeps_the_careful_one_and_all_its_languages(self):
        text = self.HEADER + "avis\tfr\tabout\t51\nnear\ten\there\t9\nnear\tnl\thow\t3\n"
        self.assertEqual(
            catalog.aside_words(text, {"near_me_sorttype": {"en": "Near"}, "phone": {"nl-BE": "Avis"}}),
            {"avis": ["about", ["fr", "nl"]], "near": ["here", ["en", "nl"]]},
        )

    def test_a_line_without_a_meaning_a_language_or_a_count_is_reported(self):
        for line in ("best\ten\tgood\t3", "best\t\thow\t3", "best\ten\thow\t0"):
            with self.subTest(line), self.assertRaises(SystemExit):
                catalog.aside_words(self.HEADER + line + "\n", {})

    def test_every_listed_phrase_was_met_in_three_searches(self):
        rows = catalog.read_bytes(catalog.ASIDES).decode().split("\n")[1:-1]
        self.assertTrue(rows)
        self.assertTrue(all(int(row.split("\t")[3]) >= 3 for row in rows))


class Plurals(unittest.TestCase):
    def lexeme(self, lemmas, *forms, kind=catalog.NOUN):
        shown = [dict(grammaticalFeatures=f, representations={k: dict(value=v) for k, v in r.items()}) for f, r in forms]
        return json.dumps(dict(lexicalCategory=kind, lemmas={k: dict(value=v) for k, v in lemmas.items()}, forms=shown)).encode()

    def test_a_plural_differs_at_the_end_or_not_at_all(self):
        self.assertEqual(catalog.change("city", "cities"), ("y", "ies"))
        self.assertEqual(catalog.change("hopital", "hopitaux"), ("l", "ux"))
        self.assertIsNone(catalog.change("man", "people"))

    def test_a_word_is_compared_as_it_is_typed(self):
        self.assertEqual(catalog.typed_key("H\u00f4pitaux"), "hopitaux")
        self.assertEqual(catalog.typed_key("\u0631\u0633\u062a\u0648\u0631\u0627\u0646\u200c\u0647\u0627"), "\u0631\u0633\u062a\u0648\u0631\u0627\u0646 \u0647\u0627")

    def test_only_the_plain_plural_of_a_noun_is_read(self):
        plural, definite = {"da": "gader"}, {"da": "gaderne"}
        lines = [
            b"[",
            self.lexeme({"da": "gade"}, ([catalog.PLURAL], plural), ([catalog.PLURAL, catalog.DEFINITE], definite)) + b",",
            self.lexeme({"da": "smuk"}, ([catalog.PLURAL], {"da": "smukke"}), kind="Q34698"),
        ]
        self.assertEqual(list(catalog.noun_plurals(lines)), [("da", "gade", "gader")])

    def test_endings_are_the_changes_enough_nouns_make(self):
        stems = [a + b + c for a in "bdfgklmnpr" for b in "aeiou" for c in "bdfgklmn"]
        nouns = [("xx", stem, stem + "s") for stem in stems] + [("xx", "oxen" + stems[0], "oxen" + stems[0] + "zz")]
        nouns += [("yy", stem, stem[::-1] + "q") for stem in stems] + [("zz", "ba", "bas")]
        self.assertEqual(catalog.plural_endings(nouns), {"xx": [["", "s"]]})


class LicenseUrls(unittest.TestCase):
    def test_arcgis_signature_becomes_a_public_item_link(self):
        item = "a" * 32
        url = f"https://ago-item-storage.s3.us-east-1.amazonaws.com/{item}/license.pdf?X-Amz-Signature=test"
        self.assertEqual(catalog.trim_license({"url": url}),
                         {"url": f"https://www.arcgis.com/sharing/rest/content/items/{item}/data"})

    def test_a_signed_url_retains_only_its_non_signing_parameters(self):
        url = "https://license.example/file?version=2&X-Amz-Credential=test&x-amz-signature=test"
        self.assertEqual(catalog.public_license_url(url), "https://license.example/file?version=2")

    def test_a_public_url_is_preserved(self):
        url = "https://license.example/item?id=12#terms"
        self.assertEqual(catalog.public_license_url(url), url)


class ExtractKey(unittest.TestCase):
    SUBDIVISIONS = {"US": ["US-CA", "US-IL", "US-NV", "US-PR", "US-TX"], "CA": ["CA-BC", "CA-ON"]}

    def key(self, codes, points, overlaps):
        return catalog.extract_key(codes, dict(points=points, overlaps=overlaps), self.SUBDIVISIONS)

    def test_a_region_takes_an_area_whose_interior_point_lies_inside_its_outline(self):
        self.assertEqual(self.key(["CA"], ["CA", "CA-ON", "FR-PM"], ["CA", "CA-ON", "CA-BC", "FR", "FR-PM"]),
                         (["CA", "FR-PM"], []))

    def test_a_region_leaves_out_the_subdivisions_its_outline_never_touches(self):
        self.assertEqual(self.key(["US"], ["US"], ["US", "US-CA", "US-IL", "US-NV", "US-TX"]),
                         (["US"], ["US-PR"]))

    def test_a_neighbour_the_outline_only_grazes_is_not_taken(self):
        self.assertEqual(self.key(["US-IL"], ["US-IL"], ["US", "US-IL", "CA", "CA-ON"]), (["US-IL"], []))

    def test_a_cut_without_codes_takes_what_its_outline_overlaps(self):
        self.assertEqual(self.key([], ["US-CA"], ["US", "US-CA", "US-NV"]),
                         (["US"], ["US-IL", "US-PR", "US-TX"]))


if __name__ == "__main__":
    unittest.main()

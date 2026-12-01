import unittest

from score_fields import compare, normalize


class FieldScoringTests(unittest.TestCase):
    def test_known_house_number_cannot_be_hidden_in_street(self):
        parts = [["12 King Street", "road"], ["Bristol", "city"]]
        fields = {"house_number": "12", "street": "kingstreet", "locality": "bristol"}
        present, absent = compare(parts, "libpostal", "example", fields, [])
        self.assertEqual(present, {"house_number": False, "street": False, "locality": True})
        self.assertEqual(absent, {})

    def test_town_in_japanese_register_matches_suburb_label(self):
        parts = [["桜町", "suburb"]]
        fields = {"street": "桜町"}
        self.assertEqual(compare(parts, "libpostal", "jp-abr", fields, [])[0], {"street": True})

    def test_absent_unit_is_explicit_and_rejects_a_dangling_label(self):
        parts = [["12", "house_number"], ["Unit", "unit"]]
        fields = {"house_number": "12"}
        self.assertEqual(compare(parts, "og", "example", fields, [])[1], {})
        self.assertEqual(compare(parts, "og", "example", fields, ["unit"])[1], {"unit": False})

    def test_latin_folding_preserves_distinctions_in_other_scripts(self):
        self.assertEqual(normalize("street", "Rue de l'Église"), "ruedeleglise")
        self.assertEqual(normalize("street", "ｶﾞ"), normalize("street", "ガ"))
        self.assertNotEqual(normalize("street", "カ"), normalize("street", "ガ"))
        self.assertNotEqual(normalize("street", "क"), normalize("street", "कि"))


if __name__ == "__main__":
    unittest.main()

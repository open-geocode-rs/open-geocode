import tempfile
import textwrap
import unittest
from pathlib import Path

import comment_lint


def problems(files):
    with tempfile.TemporaryDirectory() as root:
        for relative, source in files.items():
            path = Path(root) / relative
            path.parent.mkdir(parents=True, exist_ok=True)
            path.write_text(textwrap.dedent(source))
        return [
            (problem.path, problem.line)
            for problem in comment_lint.lint(root, sorted(path for path in files if path.endswith(".rs")))
        ]


class CommentLint(unittest.TestCase):
    def test_plain_comment_fails(self):
        self.assertEqual(problems({"src/lib.rs": "fn f() {\n    // narrate\n}\n"}), [("src/lib.rs", 2)])

    def test_safety_and_its_continuation_pass(self):
        source = """\
            fn f(p: *const u8) -> u8 {
                // SAFETY: the caller hands a valid pointer,
                // checked by the type above.
                unsafe { *p }
            }
            """
        self.assertEqual(problems({"src/lib.rs": source}), [])

    def test_comment_after_safety_with_a_gap_fails(self):
        source = "// SAFETY: fine.\nfn f() {}\n// narrate\n"
        self.assertEqual(problems({"src/lib.rs": source}), [("src/lib.rs", 3)])

    def test_module_doc_fails(self):
        self.assertEqual(problems({"src/lib.rs": "//! About.\n"}), [("src/lib.rs", 1)])

    def test_slashes_inside_a_string_pass(self):
        self.assertEqual(problems({"src/lib.rs": 'const URL: &str = "https://x";\n'}), [])

    def test_private_item_doc_fails(self):
        self.assertEqual(problems({"src/lib.rs": "/// Adds.\nfn add() {}\n"}), [("src/lib.rs", 1)])

    def test_openapi_schema_docs_pass_anywhere(self):
        source = """\
            /// A place.
            #[derive(utoipa::ToSchema)]
            struct Place {
                /// Its name.
                #[serde(default)]
                name: String,
            }
            """
        self.assertEqual(problems({"src/lib.rs": "mod http;\n", "src/http.rs": source}), [])

    def test_handler_doc_passes(self):
        source = "/// Search addresses\n#[utoipa::path(get, path = \"/v1\")]\nasync fn search() {}\n"
        self.assertEqual(problems({"src/lib.rs": source}), [])

    def test_clap_docs_pass_in_a_binary(self):
        source = """\
            #[derive(clap::Parser)]
            struct Cli {
                /// Pack directory or Pack file.
                pack: String,
            }
            /// Helper.
            pub fn helper() {}
            """
        self.assertEqual(problems({"src/main.rs": source}), [("src/main.rs", 6)])

    def test_public_function_needs_an_example(self):
        source = """\
            /// Doubles.
            pub fn double(x: u8) -> u8 { x * 2 }
            /// Halves.
            ///
            /// ```
            /// assert_eq!(demo::half(4), 2);
            /// ```
            pub fn half(x: u8) -> u8 { x / 2 }
            """
        self.assertEqual(problems({"src/lib.rs": "pub mod api;\n", "src/api.rs": source}), [("src/api.rs", 1)])

    def test_public_type_doc_passes(self):
        source = "/// An error.\npub struct Error;\n"
        self.assertEqual(problems({"src/lib.rs": "pub mod api;\n", "src/api.rs": source}), [])

    def test_hidden_module_docs_fail(self):
        source = "/// A record.\npub struct Record;\n"
        files = {"src/lib.rs": "#[doc(hidden)]\npub mod record;\n", "src/record.rs": source}
        self.assertEqual(problems(files), [("src/record.rs", 1)])

    def test_reexported_module_is_public(self):
        files = {
            "src/lib.rs": "mod http;\npub use self::http::{server as runtime};\n",
            "src/http/mod.rs": "pub mod server;\n",
            "src/http/server.rs": "/// Options.\npub struct Options;\n",
        }
        self.assertEqual(problems(files), [])

    def test_hidden_reexport_stays_private(self):
        files = {
            "src/lib.rs": "mod http;\n#[doc(hidden)]\npub use self::http::server;\n",
            "src/http/mod.rs": "pub mod server;\n",
            "src/http/server.rs": "/// Options.\npub struct Options;\n",
        }
        self.assertEqual(problems(files), [("src/http/server.rs", 1)])

    def test_reexported_item_is_public(self):
        files = {
            "src/lib.rs": "mod error;\npub use error::{Error, Result};\n",
            "src/error.rs": "/// An error.\npub struct Error;\n/// Kept private.\npub struct Other;\n",
        }
        self.assertEqual(problems(files), [("src/error.rs", 3)])

    def test_doc_in_test_module_fails(self):
        source = "#[cfg(test)]\nmod tests {\n    /// Helper.\n    pub fn helper() {}\n}\n"
        self.assertEqual(problems({"src/lib.rs": source}), [("src/lib.rs", 3)])

    def test_crate_private_field_doc_fails(self):
        source = "/// A record.\npub struct Record {\n    /// Hidden.\n    pub(crate) id: u32,\n}\n"
        self.assertEqual(problems({"src/lib.rs": "pub mod api;\n", "src/api.rs": source}), [("src/api.rs", 3)])

    def test_trait_impl_method_doc_fails(self):
        source = "pub struct A;\nimpl Default for A {\n    /// Makes one.\n    fn default() -> Self { A }\n}\n"
        self.assertEqual(problems({"src/lib.rs": "pub mod api;\n", "src/api.rs": source}), [("src/api.rs", 3)])


if __name__ == "__main__":
    unittest.main()

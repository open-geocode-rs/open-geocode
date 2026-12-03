import tempfile
import textwrap
import unittest
from pathlib import Path

import construct_lint

HELPER = "`.at(action, path)` from `crate::error::IoPathExt`, or `Error::io_path(action, path, source)`"


def problems(files):
    with tempfile.TemporaryDirectory() as root:
        for relative, source in files.items():
            path = Path(root) / relative
            path.parent.mkdir(parents=True, exist_ok=True)
            path.write_text(textwrap.dedent(source))
        return [str(problem) for problem in construct_lint.lint(root, sorted(files))]


class ConstructLint(unittest.TestCase):
    def test_building_the_variant_outside_its_file_fails_with_the_helper(self):
        source = """\
            fn open(path: &Path) -> Result<File> {
                File::open(path).map_err(|source| Error::IoPath {
                    action: "failed to open",
                    path: path.to_path_buf(),
                    source,
                })
            }
            """
        self.assertEqual(
            problems({"src/pack.rs": source}),
            [f"src/pack.rs:2: builds `Error::IoPath` by hand; use {HELPER}"],
        )

    def test_building_the_variant_in_its_own_file_passes(self):
        source = "fn io_path(path: PathBuf, source: io::Error) -> Error {\n    Error::IoPath { action: \"x\", path, source }\n}\n"
        self.assertEqual(problems({"src/error.rs": source}), [])

    def test_a_bare_or_fully_qualified_name_fails(self):
        source = """\
            fn f(path: PathBuf, source: io::Error) -> Vec<Error> {
                vec![
                    IoPath { action: "x", path: path.clone(), source },
                    crate::error::Error::IoPath { action: "x", path, source },
                ]
            }
            fn g(path: PathBuf, source: io::Error) -> Error {
                crate::error::Error::IoPath { action: "x", path, source }
            }
            """
        self.assertEqual(
            [line.split(": ")[0] for line in problems({"tests/build.rs": source})],
            ["tests/build.rs:3", "tests/build.rs:4", "tests/build.rs:8"],
        )

    def test_patterns_pass(self):
        source = """\
            fn f(error: &Error) -> bool {
                if let Error::IoPath { path, .. } = error {
                    return path.exists();
                }
                let Error::IoPath { action, .. } = error else { return false };
                match error {
                    Error::IoPath { source, .. } => source.kind() == ErrorKind::NotFound,
                    _ => matches!(error, Error::IoPath { action: "x", .. }),
                }
            }
            fn g(error: &Error) {
                assert!(matches!(error, Error::IoPath { path, .. } if path.is_absolute()));
            }
            fn h(result: &Result<()>) -> bool {
                matches!(result, Err(Error::IoPath { .. }))
            }
            fn i(first: bool, a: &Error, b: &Error) -> bool {
                matches!(if first { a } else { b }, Error::IoPath { .. })
            }
            """
        self.assertEqual(problems({"src/pack.rs": source}), [])

    def test_building_inside_the_first_argument_of_matches_fails(self):
        source = "fn f(p: PathBuf, s: io::Error) -> bool {\n    matches!(Error::IoPath { action: \"x\", path: p, source: s }, _)\n}\n"
        self.assertEqual(
            [line.split(": ")[0] for line in problems({"src/pack.rs": source})],
            ["src/pack.rs:2"],
        )

    def test_building_inside_a_matches_guard_fails(self):
        source = "fn f(path: PathBuf, source: io::Error) -> bool {\n    matches!((), _ if Error::IoPath { action: \"x\", path, source }.to_string().is_empty())\n}\n"
        self.assertEqual(
            [line.split(": ")[0] for line in problems({"src/pack.rs": source})],
            ["src/pack.rs:2"],
        )

    def test_another_struct_with_its_own_fields_passes(self):
        source = "fn f() -> Io {\n    Io { path: PathBuf::new() }\n}\n"
        self.assertEqual(problems({"src/pack.rs": source}), [])


if __name__ == "__main__":
    unittest.main()

import re
import subprocess
import sys
from dataclasses import dataclass
from pathlib import Path

import tree_sitter_rust
from tree_sitter import Language, Parser

RUST = Language(tree_sitter_rust.language())
CONTRACT_DERIVES = re.compile(r"\b(ToSchema|IntoParams|ToResponse|OpenApi|Parser|Args|Subcommand|ValueEnum)\b")
ITEMS = {
    "function_item",
    "function_signature_item",
    "struct_item",
    "enum_item",
    "union_item",
    "trait_item",
    "type_item",
    "const_item",
    "static_item",
    "mod_item",
    "macro_definition",
    "impl_item",
    "field_declaration",
    "enum_variant",
    "use_declaration",
}
FUNCTIONS = {"function_item", "function_signature_item"}


@dataclass(frozen=True)
class Problem:
    path: str
    line: int
    message: str

    def __str__(self):
        return f"{self.path}:{self.line}: {self.message}"


def text(node):
    return node.text.decode("utf-8", errors="replace")


def attributes(node):
    found = []
    sibling = node.prev_named_sibling
    while sibling is not None and sibling.type in ("attribute_item", "line_comment", "block_comment"):
        if sibling.type == "attribute_item":
            found.append(text(sibling))
        sibling = sibling.prev_named_sibling
    return found


def is_cfg_test(node):
    return any(re.search(r"cfg\s*\(\s*test\s*\)", attribute) for attribute in attributes(node))


def is_doc_hidden(node):
    return any(re.search(r"doc\s*\(\s*hidden\s*\)", attribute) for attribute in attributes(node))


def visibility(node):
    for child in node.named_children:
        if child.type == "visibility_modifier":
            return text(child)
    return None


def kind(comment):
    body = text(comment)
    if body.startswith("///") and not body.startswith("////"):
        return "outer"
    if body.startswith("/**") and not body.startswith("/***") and body != "/**/":
        return "outer"
    if body.startswith("//!") or body.startswith("/*!"):
        return "inner"
    return "plain"


class Crate:
    def __init__(self, root, library):
        self.root = root
        self.library = library
        self.public_modules = set()
        self.reexported = {}
        if library is not None:
            self.walk_module(library, (), True)

    def module_file(self, parent_file, parent_is_root, name):
        directory = parent_file.parent if parent_is_root else parent_file.with_suffix("")
        for candidate in (directory / f"{name}.rs", directory / name / "mod.rs"):
            if candidate.exists():
                return candidate
        return None

    def walk_module(self, path, module, public):
        tree = PARSER.parse(path.read_bytes())
        if public:
            self.public_modules.add(path.resolve())
        is_root = path.name in ("lib.rs", "main.rs", "mod.rs")
        self.walk_items(tree.root_node, path, is_root, module, public)

    def walk_items(self, node, path, is_root, module, public):
        for child in node.named_children:
            if child.type == "mod_item" and not is_cfg_test(child):
                name = text(child.child_by_field_name("name"))
                child_public = public and visibility(child) == "pub" and not is_doc_hidden(child)
                body = child.child_by_field_name("body")
                if body is not None:
                    continue
                file = self.module_file(path, is_root, name)
                if file is not None:
                    self.walk_module(file, module + (name,), child_public)
            elif child.type == "use_declaration" and visibility(child) == "pub" and public and not is_doc_hidden(child):
                self.record_reexport(child, path, is_root)

    def record_reexport(self, node, path, is_root):
        argument = node.child_by_field_name("argument")
        for target in use_paths(text(argument)):
            segments = [segment for segment in target if segment not in ("self", "crate")]
            if not segments:
                continue
            base = self.library.parent if target[0] == "crate" else (path.parent if is_root else path.with_suffix(""))
            directory = base
            for index, segment in enumerate(segments):
                file = None
                for candidate in (directory / f"{segment}.rs", directory / segment / "mod.rs"):
                    if candidate.exists():
                        file = candidate
                        break
                if file is None:
                    owner = directory.with_suffix(".rs") if index else path
                    if not owner.exists():
                        owner = directory / "mod.rs"
                    self.reexported.setdefault(owner.resolve(), set()).add(segment)
                    break
                if index == len(segments) - 1:
                    self.walk_module(file, (), True)
                directory = file.parent if file.name == "mod.rs" else file.with_suffix("")


def use_paths(source):
    source = re.sub(r"\s+as\s+\w+", "", source)
    source = re.sub(r"\s+", "", source)

    def expand(prefix, rest):
        if "{" not in rest:
            return [prefix + [part for part in rest.split("::") if part]]
        head, _, tail = rest.partition("{")
        inner = tail[: tail.rindex("}")]
        base = prefix + [part for part in head.split("::") if part]
        parts, depth, current = [], 0, ""
        for char in inner:
            if char == "," and depth == 0:
                parts.append(current)
                current = ""
                continue
            depth += char == "{"
            depth -= char == "}"
            current += char
        parts.append(current)
        out = []
        for part in parts:
            if part:
                out += expand(base, part)
        return out

    return [path for path in expand([], source) if path and path[-1] != "*"]


PARSER = Parser(RUST)


def target_of(comment):
    sibling = comment.next_named_sibling
    while sibling is not None and sibling.type in ("attribute_item", "line_comment", "block_comment"):
        sibling = sibling.next_named_sibling
    return sibling


def derives_contract(item):
    return any("derive" in attribute and CONTRACT_DERIVES.search(attribute) for attribute in attributes(item))


def enclosing(node, types):
    parent = node.parent
    while parent is not None and parent.type not in types:
        parent = parent.parent
    return parent


def inside_cfg_test(node):
    parent = node.parent
    while parent is not None:
        if parent.type in ITEMS and is_cfg_test(parent):
            return True
        parent = parent.parent
    return False


def in_hidden_or_private_module(node):
    parent = node.parent
    while parent is not None:
        if parent.type == "mod_item" and (visibility(parent) != "pub" or is_doc_hidden(parent)):
            return True
        parent = parent.parent
    return False


def is_contract_doc(item, crate, path):
    if item.type in FUNCTIONS and any("utoipa::path" in attribute for attribute in attributes(item)):
        return True
    if item.type in ("struct_item", "enum_item") and derives_contract(item):
        return True
    if item.type in ("field_declaration", "enum_variant"):
        owner = enclosing(item, ("struct_item", "enum_item", "union_item"))
        if owner is not None and derives_contract(owner):
            return True
    return is_public_api(item, crate, path)


def is_public_api(item, crate, path):
    if crate.library is None or inside_cfg_test(item) or in_hidden_or_private_module(item):
        return False
    resolved = path.resolve()
    module_public = resolved in crate.public_modules
    if item.type in ("field_declaration", "enum_variant"):
        owner = enclosing(item, ("struct_item", "enum_item", "union_item"))
        if owner is None or not is_public_api(owner, crate, path):
            return False
        return item.type == "enum_variant" or visibility(item) == "pub"
    if is_doc_hidden(item):
        return False
    trait = enclosing(item, ("trait_item",))
    if trait is not None:
        return is_public_api(trait, crate, path)
    impl = enclosing(item, ("impl_item",))
    if impl is not None:
        return impl.child_by_field_name("trait") is None and visibility(item) == "pub" and module_public
    name = item.child_by_field_name("name")
    if name is not None and text(name) in crate.reexported.get(resolved, ()):
        return visibility(item) == "pub"
    return module_public and visibility(item) == "pub"


def doc_block(comment):
    lines = [comment]
    sibling = comment.next_named_sibling
    while sibling is not None and sibling.type == "line_comment" and kind(sibling) == "outer":
        lines.append(sibling)
        sibling = sibling.next_named_sibling
    return lines


def is_safety(comment):
    node = comment
    while node is not None and node.type == "line_comment" and kind(node) == "plain":
        if text(node).startswith("// SAFETY:"):
            return True
        previous = node.prev_named_sibling
        if previous is None or previous.end_point.row != node.start_point.row - 1:
            return False
        node = previous
    return False


def comments(node):
    stack = [node]
    while stack:
        current = stack.pop()
        if current.type in ("line_comment", "block_comment"):
            yield current
            continue
        stack.extend(reversed(current.children))


def lint_source(source, display, path, crate):
    problems = []
    tree = PARSER.parse(source)
    seen_docs = set()
    for comment in comments(tree.root_node):
        line = comment.start_point.row + 1
        style = kind(comment)
        if style == "plain":
            if not is_safety(comment):
                problems.append(Problem(display, line, "comment; only `// SAFETY:` and contract docs may stay"))
            continue
        if style == "inner":
            problems.append(Problem(display, line, "module doc; delete it"))
            continue
        if comment.id in seen_docs:
            continue
        block = doc_block(comment)
        seen_docs.update(node.id for node in block)
        item = target_of(block[-1])
        if item is None or not is_contract_doc(item, crate, path):
            problems.append(Problem(display, line, "doc on an item outside the contract (OpenAPI, --help, public library API)"))
            continue
        if (
            item.type in FUNCTIONS
            and not any("utoipa::path" in attribute for attribute in attributes(item))
            and "```" not in "".join(text(node) for node in block)
        ):
            problems.append(Problem(display, line, "public function doc without an example; add one or delete the doc"))
    return problems


def lint(root, paths):
    root = Path(root)
    library = root / "src" / "lib.rs"
    library_crate = Crate(root, library if library.exists() else None)
    binary_crate = Crate(root, None)
    problems = []
    for relative in paths:
        path = root / relative
        in_library = relative.startswith("src/") and not (
            relative == "src/main.rs" or relative.startswith("src/bin/")
        )
        crate = library_crate if in_library else binary_crate
        problems += lint_source(path.read_bytes(), relative, path, crate)
    return problems


def tracked(root):
    output = subprocess.check_output(["git", "-C", str(root), "ls-files", "-z", "*.rs"])
    return [path for path in output.decode().split("\0") if path]


def main(argv):
    root = Path(subprocess.check_output(["git", "rev-parse", "--show-toplevel"]).decode().strip())
    paths = argv or tracked(root)
    problems = lint(root, paths)
    for problem in problems:
        print(problem)
    if problems:
        print(f"\n{len(problems)} comment(s) break the rule in AGENTS.md#comments.", file=sys.stderr)
        return 1
    return 0


if __name__ == "__main__":
    sys.exit(main(sys.argv[1:]))

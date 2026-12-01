"""Read id<TAB>query lines and run the model installed in the active environment."""

import json
import sys

from postal.parser import parse_address


for line in sys.stdin:
    key, query = line.rstrip("\r\n").split("\t", 1)
    print(json.dumps({"id": key, "tokens": parse_address(query)}, ensure_ascii=False))

"""Apply the release binary growth limit to two measured byte counts."""

import os
import sys
from pathlib import Path


def main():
    comparison, accepted = sys.argv[1:]
    sizes = Path(comparison).read_text(encoding="ascii").splitlines()
    if len(sizes) != 2 or not all(n.isdecimal() and int(n) > 0 for n in sizes):
        sys.exit("::error::Expected two positive binary sizes in bytes.")
    base, current = map(int, sizes)
    growth = (current - base) / base
    with open(os.environ["GITHUB_STEP_SUMMARY"], "a", encoding="utf-8") as report:
        print("| Binary | Base | PR | Growth |", file=report)
        print("|---|---:|---:|---:|", file=report)
        print(f"| open-geocode | {base} B | {current} B | {growth:+.4%} |", file=report)
    if current * 100 > base * 101:
        if accepted != "true":
            print("::error::Binary grew by more than 1%. Reduce it or request accept:space.")
            sys.exit(1)
        print("Growth accepted by the accept:space label.")


if __name__ == "__main__":
    main()

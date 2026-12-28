"""Names of real streets, as texts that ask for no kind of place, from the addresses of Overture Maps.

    python3 streets.py DUCKDB OUT.json

The 2,500 streets with the most addresses around the centre of each town below. Overture gathers them from the open address
files of states and towns.
"""
import csv
import io
import json
import subprocess
import sys
from pathlib import Path

FILES = "s3://overturemaps-us-west-2/release/2026-11-18.0/theme=addresses/type=address/*"
TOWNS = {
    "US": [(-93.30, 44.93), (-84.42, 33.72), (-122.70, 45.50)], "CA": [(-79.42, 43.65), (-73.58, 45.50)], "MX": [(-99.18, 19.40), (-103.38, 20.65)],
    "BR": [(-46.68, -23.57), (-43.22, -22.93)], "CO": [(-74.10, 4.62)], "CL": [(-70.67, -33.45)], "UY": [(-56.18, -34.90)],
    "DE": [(9.98, 53.55), (11.55, 48.12)], "AT": [(16.35, 48.20)], "CH": [(7.44, 46.94), (6.14, 46.20)], "BE": [(4.35, 50.84), (4.40, 51.21)],
    "FR": [(2.34, 48.85), (5.38, 43.28), (-1.58, 47.21)], "NL": [(4.88, 52.36)], "LU": [(6.12, 49.60)], "IT": [(9.18, 45.46), (14.24, 40.84)],
    "ES": [(-3.71, 40.42), (2.16, 41.38), (-5.99, 37.38)], "PT": [(-9.15, 38.72)], "DK": [(12.56, 55.67)], "NO": [(10.74, 59.92)],
    "FI": [(24.93, 60.17)], "IS": [(-21.91, 64.13)], "EE": [(24.75, 59.43)], "LV": [(24.11, 56.95)], "LT": [(25.27, 54.68)], "PL": [(21.00, 52.22)],
    "CZ": [(14.42, 50.07)], "SK": [(17.11, 48.14)], "SI": [(14.50, 46.05)], "HR": [(15.97, 45.80)], "RS": [(20.45, 44.80)], "JP": [(139.70, 35.68)],
    "TW": [(121.53, 25.04)], "SG": [(103.84, 1.30)], "HK": [(114.17, 22.30)], "AU": [(151.20, -33.88), (144.96, -37.81)], "NZ": [(174.76, -36.85)],
}


def main(duckdb, out):
    asked = ["INSTALL httpfs; LOAD httpfs; SET s3_region='us-west-2';"]
    for country, towns in TOWNS.items():
        for lon, lat in towns:
            asked.append(f"SELECT street, count(*) n FROM read_parquet('{FILES}') WHERE bbox.xmin BETWEEN {lon - 0.05} AND {lon + 0.05} "
                         f"AND bbox.ymin BETWEEN {lat - 0.04} AND {lat + 0.04} AND country = '{country}' AND street IS NOT NULL "
                         "GROUP BY street ORDER BY n DESC, street LIMIT 2500;")
    said = subprocess.run([duckdb, "-csv", "-noheader"], input="\n".join(asked), capture_output=True, text=True, check=True).stdout
    streets = sorted({row[0].strip() for row in csv.reader(io.StringIO(said)) if row and row[0].strip()})
    Path(out).write_text(json.dumps(streets, ensure_ascii=False), encoding="utf-8")
    print(len(streets), "streets")


if __name__ == "__main__":
    main(*sys.argv[1:3])

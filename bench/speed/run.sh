#!/usr/bin/env bash
set -euo pipefail
ulimit -n 65536
export HERE=$(cd "$(dirname "$0")" && pwd)
export O="${O:?Set O to the absolute path of open-geocode}" P="${P:?Set P to the Photon directory}"
export LOADSET=16-23
work=${WORK:-$HERE/work}
engines=(og photon pelias)

if [[ $1 == build ]]; then
  source_pbf=$(realpath "$2")
  mkdir "$work"
  cd "$work"
  echo "f2e7a822d79f4c1073604dd5c9663283ba23258937330fd429e160ca71eadcf8  $source_pbf" | sha256sum -c -
  echo "a89707c0045e4807b2a1180e132e68e108d998709f48b6c94b98a6e281f571a5  $P/photon-1.3.0.jar" | sha256sum -c -
  osmium tags-filter -R "$source_pbf" n/addr:housenumber -f opl | python3 "$HERE/prepare.py"
  osmium cat addresses.opl -o addresses.osm.pbf
  echo "4ccc54870e799f895428776f8c9223c3bd3fec3b20483eb3a06091ad283998fb  addresses.osm.pbf" | sha256sum -c -
  echo engine,elapsed_ms,index_bytes > imports.csv
  import_index() {
    local engine=$1 index=$2 started
    shift 2
    started=$(date +%s%3N)
    "$@"
    echo "$engine,$(( $(date +%s%3N) - started )),$(du -sb "$index" | cut -f1)" >> imports.csv
  }
  import_index og og taskset -c 8-15 "$O" pack build --input addresses.osm.pbf --pack og \
    --covers NL --memory-budget-mb 8192 &
  og_pid=$!
  import_index photon photon taskset -c 16-23 "$P/jdk/bin/java" -Xmx8g -jar "$P/photon-1.3.0.jar" \
    import -import-file dump.json -data-dir "$PWD/photon" -j 8 -languages nl,en &
  photon_pid=$!
  import_index pelias es bash "$HERE/engine.sh" pelias build
  wait "$og_pid"
  wait "$photon_pid"
  exit
fi

cd "$work"
echo "325f056b330bc303a2f102f52fb907099d5af78372585a92e00dc5a6f915265f  query.json" | sha256sum -c -
python3 "$HERE/prepare.py" urls
RESULTS=$(mktemp -d "$PWD/run.XXXXXXXX")
export RESULTS
echo "$RESULTS"
cp imports.csv "$RESULTS/"
python3 "$HERE/measure.py" init

case "$1" in
  smoke)
    for e in "${engines[@]}"; do bash "$HERE/engine.sh" "$e" smoke 16 65536 forward reverse complete; done ;;
  run)
    for e in "${engines[@]}"; do bash "$HERE/engine.sh" "$e" reverse 16 65536 reverse; done
    for e in "${engines[@]}"; do bash "$HERE/engine.sh" "$e" search 16 65536 forward complete; done
    pids=()
    for e in "${engines[@]}"; do
      python3 "$HERE/measure.py" floor "$e" &
      pids+=("$!")
    done
    for pid in "${pids[@]}"; do wait "$pid"; done
    python3 "$HERE/report.py" "$RESULTS" ;;
  *) echo "Usage: $0 build PBF | smoke | run" >&2; exit 2 ;;
esac

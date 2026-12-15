#!/usr/bin/env bash
set -euo pipefail
cd "$(dirname "$0")"
ulimit -n 65536
export OPENBLAS_NUM_THREADS=1
export RESULTS

full='0-3 4-7 16-19 20-23 24-27 28-31'

control() (
    echo 'http://127.0.0.1:17105/' > "$RESULTS/control.urls"
    taskset -c 8-15 target/release/control &
    pid=$!
    trap 'kill "$pid" 2>/dev/null || true' EXIT
    python3 measure.py control "$1" "$2"
)

check_size() {
    local engine=$1 cpu=$2 ram=$3 code trial
    for trial in 1 2 3; do
        bash engine.sh "$engine" "size${cpu}x${ram}x$trial" "$cpu" "$ram" || {
            code=$?
            if ((code == 3)); then return 1; fi
            exit "$code"
        }
    done
}

mkdir -p results
RESULTS=$(mktemp -d results/run-XXXXXXXX)
echo "$RESULTS"
echo 'engine,tag,cpus,mib,cpuset,ready_wait_ms,ready,exit,oom_kills' > "$RESULTS/starts.csv"
case ${1:-all} in
    smoke)
        for engine in og photon pelias; do bash engine.sh "$engine" smoke 8 12288; done
        exit;;
    scale)
        export LOAD_CPUS="$full"
        control full 42000
        for cpu in 1 2 4 8; do bash engine.sh og "scale$cpu" "$cpu" 12288 forward reverse complete; done
        exit;;
    floor)
        [[ $# == 2 && $2 =~ ^(og|photon|pelias)$ ]] || exit 2
        export LOAD_CPUS=2-3
        bash engine.sh "$2" reference 8 12288
        for cpu in {1..8}; do
            if check_size "$2" "$cpu" 12288; then break; fi
            if ((cpu == 8)); then exit 1; fi
        done
        low=0 high=12288
        while ((high-low > 32)); do
            mid=$(( (low+high)/64*32 ))
            if check_size "$2" "$cpu" "$mid"; then high=$mid; else low=$mid; fi
        done
        echo "Smallest passing size in this search: $cpu vCPU, $high MiB"
        exit;;
    all) ;;
    *) echo 'Usage: ./run.sh [all|smoke|scale|floor ENGINE]' >&2; exit 2;;
esac
export LOAD_CPUS='2-3 4-5 6-7'
control reduced 22000
for engine in photon pelias; do bash engine.sh "$engine" wide 8 12288 reverse forward complete; done
bash engine.sh og wide 8 12288 forward complete
export LOAD_CPUS="$full"
control full 42000
bash engine.sh og wide 8 12288 reverse
export LOAD_CPUS=2-3
for trial in 1 2 3; do
    bash engine.sh og "small$trial" 1 160 1050 2500
    bash engine.sh photon "small$trial" 2 448 350 350
    bash engine.sh pelias "small$trial" 1 3584 150 200
done
python3 report.py "$RESULTS"/*/windows.csv

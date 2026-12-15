#!/usr/bin/env bash
set -euo pipefail
cd "$(dirname "$0")"
ulimit -n 65536
export OPENBLAS_NUM_THREADS=1
export RESULTS
mkdir -p results
RESULTS=$(mktemp -d results/run-XXXXXXXX)
echo "$RESULTS"
echo 'engine,tag,cpus,mib,cpuset,ready_wait_s,ready,exit,oom_kills' > "$RESULTS/starts.csv"

measure() (
    session="run$BASHPID"
    engine=$1 tag=$2 cpu=$3 ram=$4
    shift 4
    case "$engine" in
        og) url='17100/geocode?q=Raamstraat%2094&limit=1'; group=utog;;
        photon) url='17200/api?q=Raamstraat%2094&limit=1'; group=utphoton;;
        pelias) url='17300/v1/search?text=Raamstraat%2094&size=1'; group=utrechtbench;;
        *) exit 2;;
    esac
    cg=/sys/fs/cgroup/$group.slice
    args=("$engine" "$cpu" "$ram" "$session$tag")
    sudo systemd-run --quiet --unit="$session$group" --slice="$group.slice" /usr/bin/sleep 5400
    cleanup() {
        bash engine.sh stop "${args[@]}" || true
        sudo systemctl stop "$session$group"
        sudo systemctl set-property --runtime "$group.slice" MemoryMax=infinity MemorySwapMax=infinity AllowedCPUs=
    }
    trap cleanup EXIT
    before=$(awk '$1=="oom_kill"{print $2}' "$cg/memory.events")
    t=$SECONDS ready=0
    bash engine.sh start "${args[@]}"
    for i in {1..160}; do
        if curl --max-time 2 -fs "http://127.0.0.1:$url" | grep -q '"Raamstraat"'; then ready=1; break; fi
        if [[ $(awk '$1=="oom_kill"{print $2}' "$cg/memory.events") != "$before" ]]; then break; fi
        sleep .4
    done
    elapsed=$((SECONDS-t))
    cpuset=$(cat "$cg/cpuset.cpus.effective")
    [[ $(cat "$cg/memory.max") == $((ram*1048576)) ]]
    if [[ $cpu == 1 ]]; then [[ $cpuset == 8 ]]; else [[ $cpuset == 8-$((7+cpu)) ]]; fi
    code=2
    if [[ $ready == 1 ]]; then
        if [[ $engine == pelias ]]; then
            curl -fs localhost:9200/pelias/_count | jq -e '.count == 97734'
        fi
        code=0
        python3 measure.py "$engine" "$tag" "$@" || code=$?
    fi
    after=$(awk '$1=="oom_kill"{print $2}' "$cg/memory.events")
    echo "$engine,$tag,$cpu,$ram,$cpuset,$elapsed,$ready,$code,$((after-before))" >> "$RESULTS/starts.csv"
    [[ $code == 0 && $after == "$before" ]]
)

control() (
    echo 'http://127.0.0.1:17105/' > "$RESULTS/control.urls"
    taskset -c 8-15 target/release/control &
    pid=$!
    trap 'kill "$pid" 2>/dev/null || true' EXIT
    python3 measure.py control "$1" "$2"
)

case ${1:-all} in
    smoke)
        for engine in og photon pelias; do measure "$engine" smoke 8 12288; done
        exit;;
    all) ;;
    *) echo 'Usage: ./run.sh [all|smoke]' >&2; exit 2;;
esac
export LOAD_CPUS='2-3 4-5 6-7'
control reduced 22000
for engine in photon pelias; do measure "$engine" wide 8 12288 reverse forward complete; done
measure og wide 8 12288 forward complete
export LOAD_CPUS='0-3 4-7 16-19 20-23 24-27 28-31'
control full 42000
measure og wide 8 12288 reverse
export LOAD_CPUS=2-3
for trial in 1 2 3; do
    measure og "small$trial" 1 160 1050 2500
    measure photon "small$trial" 2 448 350 350
    measure pelias "small$trial" 1 3584 150 200
done
python3 report.py "$RESULTS"/*/windows.csv

#!/usr/bin/env bash
set -euo pipefail
umask 077
root=$(cd "$(dirname "$0")" && pwd)

if [[ ${1:-} == serve ]]; then
    cd "${RUNTIME_DIRECTORY:?}"
    [[ $(stat -f -c %T .) == tmpfs ]]
    for ext in "" .places; do
        dd if="$PACK$ext" of="pack.ogp$ext" bs=4M iflag=nocache conv=excl status=none
    done
    openssl req -x509 -newkey ec -pkeyopt ec_paramgen_curve:prime256v1 -nodes -keyout ca.key \
      -days 7 -subj /CN=ridegen-local-CA -addext 'basicConstraints=critical,CA:TRUE' \
      -addext 'keyUsage=critical,keyCertSign,cRLSign' -out ca.pem
    openssl req -newkey ec -pkeyopt ec_paramgen_curve:prime256v1 -nodes -keyout server.key \
      -subj /CN=localhost -out server.csr
    cat > extensions <<'EXT'
basicConstraints=critical,CA:FALSE
keyUsage=critical,digitalSignature
extendedKeyUsage=serverAuth
subjectAltName=IP:127.0.0.1,DNS:localhost
EXT
    openssl x509 -req -in server.csr -CA ca.pem -CAkey ca.key \
      -set_serial 1 -days 7 -extfile extensions -out server.pem
    openssl verify -CAfile ca.pem -verify_ip 127.0.0.1 server.pem
    cp ca.pem "$stack/"
    "$OG" serve --bind 127.0.0.1:19860 --job-dir "$stack/jobs" --pack "$PWD/pack.ogp" >"$stack/og.log" 2>&1 &
    echo "$!" >"$stack/og.pid"
    "$ENVOY" -c "$root/envoy.yaml" --concurrency 2 --disable-hot-restart -l warning >"$stack/envoy.log" 2>&1 &
    wait -n
    exit 1
fi

usage() {
    echo "Usage: OG=... ENVOY=... ./run.sh PACK [15|all|check]" >&2
    exit 2
}
[[ $# == 1 || $# == 2 ]] || usage
mode=${2:-15}
case "$mode" in
    15|check) configurations=(15);;
    all) configurations=(30 16 14 13 15);;
    *) usage;;
esac
PACK=$(realpath -e "$1")
OG=$(realpath -e "${OG:?Set OG to the open-geocode binary}")
ENVOY=$(realpath -e "${ENVOY:?Set ENVOY to Envoy 1.40.2 for Linux x86_64}")
export PACK OG ENVOY
[[ -r $PACK.places && -x $OG && -x $ENVOY ]]
cd "$root"
echo "1d64506e25c1844f146162ddb2ece7010fa4e784faddb40a079021491f1f03cc  $ENVOY" | sha256sum -c -
TICK_HZ=$(getconf CLK_TCK)
export TICK_HZ
ulimit -n 16384
cargo build --locked --release
gen=$(realpath "${CARGO_TARGET_DIR:-target}/release/ridegen")
mkdir -p results
batch=$(mktemp -d "$root/results/run-XXXXXXXX")
echo "$batch"
sha256sum "$PACK" "$PACK.places" "$OG" "$ENVOY" "$gen" cases.tsv envoy.yaml >"$batch/files.sha256"

snapshot() {
    curl -fsS 'http://127.0.0.1:19862/stats?usedonly' |
        grep -E '^(http.ridegen.downstream_rq_total|cluster.og.upstream_rq_(total|retry)):' >"$1.envoy"
    cat "$group"/memory.{current,peak,max,events} >"$1.system"
}

trial() (
    mkdir "$stack/$1"
    cd "$stack/$1"
    cp ../ca.pem .
    pid=$(cat ../og.pid)
    grep Cpus_allowed_list "/proc/$pid/status" >affinity
    [[ $(awk '{print $2}' affinity) == "$cpus" ]]
    snapshot before
    taskset -c 0-1 "$gen" "$pid" "$2" "$3" "$4"
    snapshot after
)

for n in "${configurations[@]}"; do
    budget=10737418240
    case "$n" in
        30) budget=12000000000;;
        16) budget=11000000000;;
    esac
    cpus=$((32-n))-31
    export stack="$batch/$n"
    mkdir "$stack"
    unit=ridegen-${batch##*/}-$n
    for port in 19860 19861 19862; do
        if [[ -n $(ss -lntH "sport = :$port") ]]; then echo "Port $port busy" >&2; exit 1; fi
    done
    systemd-run --user --collect -u "$unit" -p RuntimeDirectory="$unit" -p RuntimeDirectoryMode=0700 \
        -p LimitNOFILE=16384 -p MemoryMax="$budget" -p MemorySwapMax=0 -p RuntimeMaxSec=30min \
        --setenv=MALLOC_ARENA_MAX=4 --setenv=OG --setenv=PACK --setenv=ENVOY --setenv=stack \
        /usr/bin/taskset -c "$cpus" /bin/bash "$root/run.sh" serve
    trap 'systemctl --user stop "$unit"' EXIT
    for i in {1..180}; do
        if [[ -s $stack/ca.pem ]] && curl -fs --http2 --cacert "$stack/ca.pem" --max-time 3 \
            'https://127.0.0.1:19861/autocomplete?q=toronto' -o /dev/null; then break; fi
        if ((i == 180)) || ! systemctl --user is-active --quiet "$unit"; then
            journalctl --user -u "$unit" -n 10
            exit 1
        fi
        sleep 1
    done
    group=/sys/fs/cgroup$(systemctl --user show "$unit" -p ControlGroup --value)
    if [[ $n == 30 || $mode == check ]]; then trial check 1 55 check; fi
    if [[ $mode != check ]]; then
        for i in 1 2 3; do
            trial "peak$i" 1 "$((100+i))" trial
            if [[ $n == 30 ]]; then trial "double$i" 2 "$((200+i))" trial; fi
            if [[ $n == 13 ]]; then break; fi
        done
    fi
    systemctl --user stop "$unit"
    trap - EXIT
done
shopt -s nullglob
runs=("$batch"/*/{peak,double}*)
if [[ $mode == check ]]; then runs=("$stack/check"); fi
python3 report.py "${runs[@]}" >"$batch/results.csv"
cat "$batch/results.csv"

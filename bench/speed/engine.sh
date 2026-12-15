#!/usr/bin/env bash
set -euo pipefail
image() { awk -v k="pelias/$1@" 'index($1,k)==1 {print $1}' images.txt; }
es() {
  docker run --ulimit nofile=65536:65536 -d --name "$1" --network host --user 1000:1000 --cgroup-parent="$slice" \
    --ulimit memlock=-1:-1 -e 'ES_JAVA_OPTS=-Xms512m -Xmx512m' -e node.processors="$2" \
    -v "$PWD/elasticsearch.yml:/usr/share/elasticsearch/config/elasticsearch.yml:ro" \
    -v "$PWD/es:/usr/share/elasticsearch/data" "$(image elasticsearch)"
}
built() {
  printf '%s,%s,%s\n' "$1" "$(( $(date +%s%3N) - started ))" "$(du -sb "$2" | cut -f1)" >> build.csv
}
slice=utrechtbench.slice
if [[ $1 == build ]]; then
  mkdir og photon es
  cargo build --release --locked
  echo "a89707c0045e4807b2a1180e132e68e108d998709f48b6c94b98a6e281f571a5  $P/photon-1.3.0.jar" | sha256sum -c -
  echo "92863d252b2a827d3556db35a7cb6e34da6293d2bffa147a5233c276ae90b68c  addresses.osm.pbf" | sha256sum -c -
  osmium cat addresses.osm.pbf -f osm | python3 prepare.py
  echo engine,elapsed_ms,index_bytes > build.csv
  started=$(date +%s%3N)
  taskset -c 16-23 "$O" pack build --input addresses.osm.pbf --pack og --covers NL --memory-budget-mb 2048
  built og og
  started=$(date +%s%3N)
  taskset -c 24-31 "$P/jdk/bin/java" -Xmx2g -jar "$P/photon-1.3.0.jar" import \
    -import-file dump.json -data-dir "$PWD/photon" -j 4 -languages nl,en
  built photon photon
  started=$(date +%s%3N)
  es utbuild$$ 8
  trap 'docker stop --timeout -1 utbuild$$' EXIT
  curl --retry 60 --retry-delay 1 --retry-connrefused -fsS http://127.0.0.1:9200
  for name in schema openstreetmap; do
    cmd=start
    if [[ $name == schema ]]; then cmd=create_index; fi
    docker run --network host --user 1000:1000 --cpuset-cpus 16-23 \
      -v "$PWD/pelias.json:/code/pelias.json:ro" -v "$PWD/addresses.osm.pbf:/data/addresses.osm.pbf:ro" \
      "$(image "$name")" ./bin/"$cmd"
  done
  curl -fsS -XPOST localhost:9200/pelias/_refresh
  curl -fsS localhost:9200/pelias/_count | jq -e '.count == 97734'
  built pelias es
  exit
fi

engine=$1 tag=$2 cpu=$3 ram=$4
shift 4
[[ $engine == og || $engine == photon || $engine == pelias ]]
[[ $cpu =~ ^[1-8]$ && $ram =~ ^[0-9]+$ ]]
session="run$$"
if [[ $engine != pelias ]]; then slice="ut$engine.slice"; fi
cg="/sys/fs/cgroup/$slice"
port=$(jq -er --arg name "$engine" '.[$name].port' ../endpoints.json)
path=$(jq -er --arg name "$engine" '.[$name].forward | sub("[{]q[}]"; "Raamstraat%2094")' ../endpoints.json)
url="$port$path"

cleanup() {
  if [[ $engine == pelias ]]; then
    docker stop --timeout 2 "utapi$session" || true
    docker stop --timeout -1 "utlib$session" "utes$session" || true
  else
    sudo systemctl stop "ut$engine$session.service" || true
  fi
  sudo systemctl stop "$session"
  sudo systemctl set-property --runtime "$slice" MemoryMax=infinity MemorySwapMax=infinity AllowedCPUs=
}

sudo systemd-run --quiet --unit="$session" --slice="$slice" /usr/bin/sleep 5400
trap cleanup EXIT
before=$(awk '$1=="oom_kill"{print $2}' "$cg/memory.events")
t=$(date +%s%3N) ready=0
sudo systemctl set-property --runtime "$slice" AllowedCPUs="8-$((7+cpu))" MemoryMax="${ram}M" MemorySwapMax=0
if [[ $engine == pelias ]]; then
  es "utes$session" "$cpu"
  args=(--ulimit nofile=65536:65536 -d --network host --user 1000:1000 --cgroup-parent="$slice")
  docker run "${args[@]}" --name "utlib$session" "$(image libpostal-service)" -host 127.0.0.1
  docker run "${args[@]}" --name "utapi$session" -e HOST=127.0.0.1 -e PORT="$port" -e CPUS="$cpu" \
    -v "$PWD/pelias.json:/code/pelias.json:ro" "$(image api)"
else
  copy="$PWD/$engine$session"
  test ! -e "$copy"
  sudo systemd-run --quiet --wait --uid=ubuntu --slice="$slice" /usr/bin/cp -r --reflink=never "$PWD/$engine" "$copy"
  if [[ $engine == og ]]; then
    cmd=("$O" serve --pack "$copy" --bind "127.0.0.1:$port" --job-dir "$PWD/jobs")
  else
    heap=$((ram > 4096 ? 2048 : ram/2))
    initial=$((ram > 4096 ? 256 : 128))
    if ((initial > heap)); then initial=$heap; fi
    cmd=("$P/jdk/bin/java" -XX:ActiveProcessorCount="$cpu" "-Xms${initial}m" "-Xmx${heap}m"
      -jar "$P/photon-1.3.0.jar" serve -data-dir "$copy" -listen-ip 127.0.0.1 -listen-port "$port")
  fi
  sudo systemd-run --property=LimitNOFILE=65536 --working-directory="$PWD" --uid=ubuntu \
    --unit="ut$engine$session" --slice="$slice" "${cmd[@]}"
fi

for i in {1..160}; do
    if curl --max-time 2 -fs "http://127.0.0.1:$url" | grep -q '"Raamstraat"'; then ready=1; break; fi
    if [[ $(awk '$1=="oom_kill"{print $2}' "$cg/memory.events") != "$before" ]]; then break; fi
    sleep .4
done
elapsed=$(( $(date +%s%3N) - t ))
cpuset=$(cat "$cg/cpuset.cpus.effective")
[[ $(cat "$cg/memory.max") == $((ram*1048576)) ]]
if [[ $cpu == 1 ]]; then [[ $cpuset == 8 ]]; else [[ $cpuset == 8-$((7+cpu)) ]]; fi
code=2
if [[ $ready == 1 ]]; then
    if [[ $engine == pelias ]]; then
        curl -fs localhost:9200/pelias/_count | jq -e '.count == 97734'
    fi
    code=0
    CGROUP="$cg" python3 measure.py "$engine" "$tag" "$@" || code=$?
fi
after=$(awk '$1=="oom_kill"{print $2}' "$cg/memory.events")
echo "$engine,$tag,$cpu,$ram,$cpuset,$elapsed,$ready,$code,$((after-before))" >> "$RESULTS/starts.csv"
if (( after > before || code == 3 )); then exit 3; fi
exit "$code"

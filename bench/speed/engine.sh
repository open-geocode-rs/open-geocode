#!/usr/bin/env bash
set -euo pipefail
image() { awk -v k="pelias/$1@" 'index($1,k)==1 {print $1}' "$HERE/images.txt"; }
es() {
  docker run --ulimit nofile=65536:65536 -d --name "$1" --network host --user 1000:1000 "${limits[@]}" \
    --ulimit memlock=-1:-1 -e "ES_JAVA_OPTS=-Xms${heap}m -Xmx${heap}m" -e node.processors="$2" \
    -v "$HERE/elasticsearch.yml:/usr/share/elasticsearch/config/elasticsearch.yml:ro" \
    -v "$copy:/usr/share/elasticsearch/data" "$(image elasticsearch)"
}
count() { curl -fs localhost:9200/pelias/_count | jq -e '.count == 9607380'; }
engine=$1
if [[ $2 == build ]]; then
  heap=2048
  limits=(--cpuset-cpus 0-7)
  copy="$PWD/es"
  mkdir es
  es "nlbuild$$" 8
  trap 'docker stop --timeout -1 "nlbuild$$"' EXIT
  curl --retry 60 --retry-delay 1 --retry-connrefused -fsS http://127.0.0.1:9200
  for name in schema openstreetmap; do
    cmd=start
    if [[ $name == schema ]]; then cmd=create_index; fi
    docker run --network host --user 1000:1000 "${limits[@]}" \
      -v "$HERE/pelias.json:/code/pelias.json:ro" -v "$PWD/addresses.osm.pbf:/data/addresses.osm.pbf:ro" \
      "$(image "$name")" ./bin/"$cmd"
  done
  curl -fsS -XPOST localhost:9200/pelias/_refresh
  count
  exit
fi

tag=$2 cpu=$3 ram=$4
offset=0 heap=6144
if [[ $tag == floor-* ]]; then
  heap=2048
  case "$engine" in
    og) export LOADSET=16-17 ;;
    photon) offset=4; if ((cpu > 4)); then offset=22; fi; export LOADSET=18-19 ;;
    pelias) offset=8; export LOADSET=20-21 ;;
  esac
fi
shift 4
[[ $engine == og || $engine == photon || $engine == pelias ]]
[[ $cpu =~ ^([1-8]|16)$ && $ram =~ ^[0-9]+$ ]]
session="run$$"
slice="nlbench$session.slice"
cg="/sys/fs/cgroup/$slice"
port=$(jq -er --arg name "$engine" '.[$name].port' "$HERE/endpoints.json")
path=$(jq -er --arg name "$engine" '.[$name].forward | sub("[{]q[}]"; "Raamstraat%2094")' "$HERE/endpoints.json")
url="$port$path"

cleanup() {
  if [[ $engine == pelias ]]; then
    docker stop --timeout 2 "nlapi$session" || true
    docker stop --timeout -1 "nllib$session" "nles$session" || true
  else
    sudo systemctl stop "nl$engine$session.service" || true
  fi
  sudo systemctl stop "$session"
  sudo systemctl stop "$slice"
}

sudo systemd-run --quiet --unit="$session" --slice="$slice" /usr/bin/sleep 5400
trap cleanup EXIT
before=$(awk '$1=="oom_kill"{print $2}' "$cg/memory.events")
ready=0
sudo systemctl set-property --runtime "$slice" AllowedCPUs="$offset-$((offset+cpu-1))" MemoryMax="${ram}M" MemorySwapMax=0
limits=(--cgroup-parent="$slice")
index=$engine
if [[ $engine == pelias ]]; then index=es; fi
copy="$RESULTS/$session"
test ! -e "$copy"
sudo systemd-run --quiet --wait --uid=ubuntu --slice="$slice" /usr/bin/cp -r --reflink=never "$PWD/$index" "$copy"
t=$(date +%s%3N)
if [[ $engine == pelias ]]; then
  es "nles$session" "$cpu"
  args=(--ulimit nofile=65536:65536 -d --network host --user 1000:1000 "${limits[@]}")
  docker run "${args[@]}" --name "nllib$session" "$(image libpostal-service)" -host 127.0.0.1
  docker run "${args[@]}" --name "nlapi$session" -e HOST=127.0.0.1 -e PORT="$port" -e CPUS="$cpu" \
    -v "$HERE/pelias.json:/code/pelias.json:ro" "$(image api)"
else
  if [[ $engine == og ]]; then
    cmd=("$O" serve --pack "$copy" --bind "127.0.0.1:$port" --job-dir "$PWD/jobs")
  else
    initial=$((ram > 4096 ? 2048 : 128))
    if ((initial > heap)); then initial=$heap; fi
    cmd=("$P/jdk/bin/java" -XX:ActiveProcessorCount="$cpu" "-Xms${initial}m" "-Xmx${heap}m"
      -jar "$P/photon-1.3.0.jar" serve -data-dir "$copy" -listen-ip 127.0.0.1 -listen-port "$port")
  fi
  sudo systemd-run --property=LimitNOFILE=65536 --working-directory="$PWD" --uid=ubuntu \
    --unit="nl$engine$session" --slice="$slice" "${cmd[@]}"
fi

for i in {1..160}; do
    if curl --max-time 2 -fs "http://127.0.0.1:$url" | grep -q '"Raamstraat"'; then ready=1; break; fi
    if [[ $(awk '$1=="oom_kill"{print $2}' "$cg/memory.events") != "$before" ]]; then break; fi
    sleep .4
done
elapsed=$(( $(date +%s%3N) - t ))
cpuset=$(cat "$cg/cpuset.cpus.effective")
[[ $(cat "$cg/memory.max") == $((ram*1048576)) ]]
if [[ $cpu == 1 ]]; then [[ $cpuset == "$offset" ]]; else [[ $cpuset == $offset-$((offset+cpu-1)) ]]; fi
code=2
if [[ $ready == 1 ]]; then
    if [[ $engine == pelias ]]; then
        count
    fi
    code=0
    CGROUP="$cg" python3 "$HERE/measure.py" "$engine" "$tag" "$@" || code=$?
fi
after=$(awk '$1=="oom_kill"{print $2}' "$cg/memory.events")
echo "$engine,$tag,$cpu,$ram,$cpuset,$elapsed,$ready,$code,$((after-before))" >> "$RESULTS/starts.csv"
if (( after > before || code == 3 )); then exit 3; fi
exit "$code"

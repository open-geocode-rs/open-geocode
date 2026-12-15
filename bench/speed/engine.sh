#!/usr/bin/env bash
set -euo pipefail
image() { awk -v k="pelias/$1@" 'index($1,k)==1 {print $1}' images.txt; }
es() {
  docker run --ulimit nofile=65536:65536 -d --name "$1" --network host --user 1000:1000 --cgroup-parent=utrechtbench.slice \
    --ulimit memlock=-1:-1 -e 'ES_JAVA_OPTS=-Xms512m -Xmx512m' -e node.processors="$2" \
    -v "$PWD/../engines/pelias/elasticsearch.yml:/usr/share/elasticsearch/config/elasticsearch.yml:ro" \
    -v "$PWD/es:/usr/share/elasticsearch/data" "$(image elasticsearch)"
}
if [[ $1 == build ]]; then
  mkdir og photon es
  cargo build --release --locked
  echo "a89707c0045e4807b2a1180e132e68e108d998709f48b6c94b98a6e281f571a5  $P/photon-1.3.0.jar" | sha256sum -c -
  echo "92863d252b2a827d3556db35a7cb6e34da6293d2bffa147a5233c276ae90b68c  addresses.osm.pbf" | sha256sum -c -
  osmium cat addresses.osm.pbf -f osm | python3 prepare.py
  time taskset -c 16-23 "$O" pack build --input addresses.osm.pbf --pack og --covers NL --memory-budget-mb 2048
  time taskset -c 24-31 "$P/jdk/bin/java" -Xmx2g -jar "$P/photon-1.3.0.jar" import \
    -import-file dump.json -data-dir "$PWD/photon" -j 4 -languages nl,en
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
  exit
fi

action=$1; shift
engine=$1; cpus=$2; mb=$3; tag=$4
[[ $tag =~ ^[a-zA-Z0-9]+$ && $cpus =~ ^[1-8]$ && $mb =~ ^[0-9]+$ ]]
case "$engine" in
  og) slice=utog.slice;;
  photon) slice=utphoton.slice;;
  pelias) slice=utrechtbench.slice;;
  *) exit 2;;
esac
if [[ $action == stop ]]; then
  if [[ $engine == pelias ]]; then
    docker stop --timeout 2 "utapi$tag"
    docker stop --timeout -1 "utlib$tag" "utes$tag"
  else
    sudo systemctl stop "ut$engine$tag.service" || true
  fi
  exit
fi
[[ $action == start ]]
sudo systemctl set-property --runtime "$slice" AllowedCPUs="8-$((7+cpus))" MemoryMax="${mb}M" MemorySwapMax=0
if [[ $engine == pelias ]]; then
  es "utes$tag" "$cpus"
  args=(--ulimit nofile=65536:65536 -d --network host --user 1000:1000 --cgroup-parent="$slice")
  docker run "${args[@]}" --name "utlib$tag" "$(image libpostal-service)" -host 127.0.0.1
  docker run "${args[@]}" --name "utapi$tag" -e HOST=127.0.0.1 -e PORT=17300 -e CPUS="$cpus" \
    -v "$PWD/pelias.json:/code/pelias.json:ro" "$(image api)"
  exit
fi
copy="$PWD/$engine$tag"
test ! -e "$copy"
sudo systemd-run --quiet --wait --uid=ubuntu --slice="$slice" /usr/bin/cp -r --reflink=never "$PWD/$engine" "$copy"
if [[ $engine == og ]]; then
  cmd=("$O" serve --pack "$copy" --bind 127.0.0.1:17100 --job-dir "$PWD/jobs")
else
  cmd=("$P/jdk/bin/java" -XX:ActiveProcessorCount="$cpus" -Xms$((mb>4096?256:128))m -Xmx$((mb>4096?2048:mb/2))m
    -jar "$P/photon-1.3.0.jar" serve -data-dir "$copy" -listen-ip 127.0.0.1 -listen-port 17200)
fi
sudo systemd-run --property=LimitNOFILE=65536 --working-directory="$PWD" --uid=ubuntu \
  --unit="ut$engine$tag" --slice="$slice" "${cmd[@]}"

#!/usr/bin/env bash
# First installation, and update after changes. Usage: ./setup.sh [hub-domain ntfy-domain]
set -euo pipefail
cd "$(dirname "$0")"

if [ ! -f .env ]; then
  [ $# = 2 ] || { echo "Usage: ./setup.sh hub.example.com ntfy.example.com" >&2; exit 1; }
  read -rsp "Anthropic API key: " key; echo
  secret() { head -c 16 /dev/urandom | od -An -tx1 | tr -d ' \n'; }
  (umask 077; sed -e "s|^ANTHROPIC_API_KEY=.*|ANTHROPIC_API_KEY=$key|" \
    -e "s|hub.example.com|$1|" -e "s|ntfy.example.com|$2|" \
    -e "s|^HUB_PASSWORD=.*|HUB_PASSWORD=$(secret)|" \
    -e "s|^NTFY_PASSWORD=.*|NTFY_PASSWORD=$(secret)|" .env.example >.env)
fi
get() { sed -n "s/^$1=//p" .env; }

docker build -t agent-hub-agent agent
docker compose up -d --build
for _ in $(seq 30); do
  docker compose exec -T -e NTFY_PASSWORD="$(get NTFY_PASSWORD)" ntfy \
    ntfy user add --role=admin --ignore-exists "$(get NTFY_USER)" && break
  sleep 1
done

cat <<END

Hub:   $(get PUBLIC_URL)
       password $(get HUB_PASSWORD)
Phone: install the ntfy app, add the server https://$(get NTFY_DOMAIN)
       user $(get NTFY_USER), password $(get NTFY_PASSWORD), then subscribe to the topic "$(get NTFY_TOPIC)"
END

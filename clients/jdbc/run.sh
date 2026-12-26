#!/usr/bin/env bash
# JDBC e2e (#480): the unmodified official driver against snowmock.
#
# Needs: java 17 or later, curl, python3, a built snowmock binary
# (SNOWMOCK_BIN, default target/debug/snowmock). The driver is downloaded from
# Maven Central once (100 MB); JDBC_VERSION tries another 4.x.
set -euo pipefail
cd "$(dirname "$0")"

BIN="${SNOWMOCK_BIN:-../../target/debug/snowmock}"
PINNED="$(sed -n '/<artifactId>snowflake-jdbc</,/<\/dependency>/s:.*<version>\(.*\)</version>.*:\1:p' pom.xml)"
VERSION="${JDBC_VERSION:-$PINNED}"
JAR="target/snowflake-jdbc-$VERSION.jar"
if [ ! -f "$JAR" ]; then
  mkdir -p target
  # Waits longer each time, 2 minutes in all: Maven Central answers 429 to many
  # downloads from one network. Not longer, if it asks for that.
  curl -fsSL --retry 7 --retry-max-time 240 -o "$JAR.part" \
    "https://repo1.maven.org/maven2/net/snowflake/snowflake-jdbc/$VERSION/snowflake-jdbc-$VERSION.jar"
  mv "$JAR.part" "$JAR"
fi
# Also when it comes from a cache. Only the pinned version has a checksum.
if [ "$VERSION" = "$PINNED" ] \
  && [ "$(sha256sum "$JAR" | cut -d' ' -f1)  $(basename "$JAR")" != "$(cat driver.sha256)" ]; then
  echo "$JAR is not the file that driver.sha256 names" >&2
  exit 1
fi

PORT="$(python3 -c 'import socket; s=socket.socket(); s.bind(("127.0.0.1",0)); print(s.getsockname()[1])')"
WORK="$(mktemp -d)"
SNOWMOCK_LOG="${SNOWMOCK_LOG:-warn}" "$BIN" --host 127.0.0.1 --port "$PORT" --log-format pretty &
SNOWMOCK_PID=$!
cleanup() {
  kill "$SNOWMOCK_PID" 2>/dev/null || true
  rm -rf "$WORK"
}
trap cleanup EXIT

for _ in $(seq 1 50); do
  curl -fs "http://127.0.0.1:$PORT/healthz" >/dev/null && break
  sleep 0.1
done

java -Djava.util.logging.config.file=logging.properties -cp "$JAR" E2e.java "$PORT" "$WORK"

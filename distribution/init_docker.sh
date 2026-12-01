#!/usr/bin/env bash
TERMINUSDB_SERVER_PORT=${TERMINUSDB_SERVER_PORT:-6363}

file_env() {
	local var="$1"
	local fileVar="${var}_FILE"
	local def="${2:-}"
	if [ "${!var:-}" ] && [ "${!fileVar:-}" ]; then
		echo >&2 "error: both $var and $fileVar are set (but are exclusive)"
		exit 1
	fi
	local val="$def"
	if [ "${!var:-}" ]; then
		val="${!var}"
	elif [ "${!fileVar:-}" ]; then
		val="$(< "${!fileVar}")"
	fi
	export "$var"="$val"
	unset "$fileVar"
}
file_env 'TERMINUSDB_ADMIN_PASS'
TERMINUSDB_ADMIN_PASS=${TERMINUSDB_ADMIN_PASS:-root}

# The guard has to test the path the server will actually use, which is
# <storage root>/db where the root comes from TERMINUSDB_STORE (the Dockerfile
# exports it; keep the same default here so a `docker run --env TERMINUSDB_STORE=...`
# moves the guard with the store).
#
# This used to hardcode /app/terminusdb/storage/db while the server, with
# TERMINUSDB_STORE unset, kept its databases under ~/.terminusdb/db. The test
# therefore never matched and `store init` ran on EVERY container start — on
# an already-initialised store it is a no-op that logs, which is why nobody
# noticed, but it also meant the directory being tested was never the
# directory being initialised.
# Exported, not merely assigned: `store init` and `serve` below are child
# processes and resolve the store from the environment, so a plain assignment
# would leave the guard and the server disagreeing again whenever the image's
# ENV is absent (running this script outside the image, or `--env-file` clearing it).
export TERMINUSDB_STORE=${TERMINUSDB_STORE:-/app/terminusdb/storage}
if [ ! -d "$TERMINUSDB_STORE/db" ]; then
    /app/terminusdb/terminusdb store init --key "$TERMINUSDB_ADMIN_PASS"
fi

if [ -n "${TERMINUSDB_ADMIN_SET_PASS:-}" ]; then
    /app/terminusdb/terminusdb user password admin --password "$TERMINUSDB_ADMIN_SET_PASS" || exit 1
fi

exec /app/terminusdb/terminusdb serve


#!/usr/bin/env bash
# Terraform e2e (#54): apply, expect no drift, change a warehouse and then a
# grant outside Terraform, expect exactly that drift each time, destroy. Prints every statement the
# provider sent (snowmock's debug query log) so gaps are easy to find.
#
# Needs: terraform, python3, a built snowmock binary (SNOWMOCK_BIN, default
# target/debug/snowmock).
set -euo pipefail
cd "$(dirname "$0")"

BIN="${SNOWMOCK_BIN:-../../target/debug/snowmock}"
PORT="$(python3 -c 'import socket; s=socket.socket(); s.bind(("127.0.0.1",0)); print(s.getsockname()[1])')"
LOG="$PWD/snowmock.log"

SNOWMOCK_LOG="info,snowmock_server=debug" "$BIN" --host 127.0.0.1 --port "$PORT" --log-format json >"$LOG" 2>&1 &
SNOWMOCK_PID=$!

statements() {
  echo "::group::Statements the provider sent (distinct, in first-seen order)"
  python3 - "$LOG" <<'PY'
import json, sys
seen = []
for line in open(sys.argv[1]):
    try:
        rec = json.loads(line)
    except ValueError:
        continue
    fields = rec.get("fields", {})
    if fields.get("message") == "query" and fields.get("sql") not in seen:
        seen.append(fields["sql"])
    elif rec.get("level") in ("WARN", "ERROR"):
        print(f"[{rec['level']}] {fields}")
print("\n".join(seen))
PY
  echo "::endgroup::"
}
cleanup() {
  status=$?
  statements
  kill "$SNOWMOCK_PID" 2>/dev/null || true
  exit "$status"
}
trap cleanup EXIT

for _ in $(seq 1 50); do
  curl -fs "http://127.0.0.1:$PORT/healthz" >/dev/null && break
  sleep 0.1
done

export TF_VAR_port="$PORT"
export TF_IN_AUTOMATION=1
export SNOWFLAKE_USER="terraform"
# A throwaway value: snowmock accepts any password.
SNOWFLAKE_PASSWORD="$(python3 -c 'import secrets; print(secrets.token_hex(8))')"
export SNOWFLAKE_PASSWORD

rm -rf .terraform.tfstate.lock.info terraform.tfstate terraform.tfstate.backup

echo "::group::terraform init"
terraform init -input=false -no-color
echo "::endgroup::"

echo "::group::create the objects to grant on"
python3 sfexec.py "$PORT" \
  "create database TF_E2E_DB" \
  "create table TF_E2E_DB.PUBLIC.T (id int)" \
  "create schema TF_E2E_DB.OWNED" \
  "create table TF_E2E_DB.OWNED.T (id int)"
echo "::endgroup::"

echo "::group::terraform apply"
terraform apply -input=false -no-color -auto-approve
echo "::endgroup::"

echo "::group::terraform plan (expect no changes)"
set +e
terraform plan -input=false -no-color -detailed-exitcode
code=$?
set -e
echo "::endgroup::"
if [ "$code" -ne 0 ]; then
  echo "::error::plan after apply reported changes (exit $code): snowmock's read-back differs from what was applied"
  exit 1
fi

# The provider doesn't read back every form of grant (ALL PRIVILEGES, ON ALL
# TABLES), so a plan without changes doesn't prove that they were stored.
expect_grant() {
  python3 sfexec.py "$PORT" "$1" >grants.txt
  cat grants.txt
  if ! grep -qF "$2" grants.txt; then
    echo "::error::$1: expected a row with $2"
    exit 1
  fi
}
echo "::group::read back the grants that a plan may not check"
expect_grant "show grants on database TF_E2E_DB" "'CREATE SCHEMA', 'DATABASE', 'TF_E2E_DB', 'ROLE', 'TF_E2E_ROLE'"
expect_grant "show grants to role TF_E2E_PARENT" "'SELECT', 'TABLE', 'TF_E2E_DB.PUBLIC.T', 'ROLE', 'TF_E2E_PARENT'"
expect_grant "show grants on table TF_E2E_DB.OWNED.T" "'OWNERSHIP', 'TABLE', 'TF_E2E_DB.OWNED.T', 'ROLE', 'TF_E2E_ROLE'"
expect_grant "show grants to database role TF_E2E_DB.TF_E2E_DB_ROLE" "'SELECT', 'TABLE', 'TF_E2E_DB.PUBLIC.T', 'DATABASE_ROLE', 'TF_E2E_DB_ROLE'"
expect_grant "show grants to database role TF_E2E_DB.TF_E2E_DB_ROLE" "'USAGE', 'SCHEMA', 'TF_E2E_DB.PUBLIC', 'DATABASE_ROLE', 'TF_E2E_DB_ROLE'"
expect_grant "show grants of database role TF_E2E_DB.TF_E2E_DB_ROLE" "'TF_E2E_DB.TF_E2E_DB_ROLE', 'ROLE', 'TF_E2E_PARENT'"
echo "::endgroup::"

echo "::group::change the warehouse outside Terraform"
python3 sfexec.py "$PORT" "alter warehouse TF_E2E_WH set warehouse_size = 'SMALL'"
echo "::endgroup::"

echo "::group::terraform plan (expect drift on warehouse_size only)"
set +e
terraform plan -input=false -no-color -detailed-exitcode >plan.txt
code=$?
set -e
cat plan.txt
echo "::endgroup::"
if [ "$code" -ne 2 ] || ! grep -q 'warehouse_size' plan.txt \
  || ! grep -q 'Plan: 0 to add, 1 to change, 0 to destroy' plan.txt; then
  echo "::error::expected exactly one change (warehouse_size) after the external ALTER (exit $code)"
  exit 1
fi

echo "::group::revoke a privilege outside Terraform"
python3 sfexec.py "$PORT" "alter warehouse TF_E2E_WH set warehouse_size = 'XSMALL'" \
  "revoke insert on table TF_E2E_DB.PUBLIC.T from role TF_E2E_ROLE"
echo "::endgroup::"

echo "::group::terraform plan (expect drift on the grants of one table only)"
set +e
terraform plan -input=false -no-color -detailed-exitcode >plan.txt
code=$?
set -e
cat plan.txt
echo "::endgroup::"
if [ "$code" -ne 2 ] || ! grep -q 'snowflake_grant_privileges_to_account_role.table will be' plan.txt \
  || ! grep -q 'Plan: 0 to add, 1 to change, 0 to destroy' plan.txt; then
  echo "::error::expected exactly one change (the privileges on the table) after the external REVOKE (exit $code)"
  exit 1
fi

echo "::group::terraform destroy"
terraform destroy -input=false -no-color -auto-approve
echo "::endgroup::"

echo "::group::the table's ownership is back with the provider's role"
expect_grant "show grants on table TF_E2E_DB.OWNED.T" "'OWNERSHIP', 'TABLE', 'TF_E2E_DB.OWNED.T', 'ROLE', 'SYSADMIN'"
echo "::endgroup::"
echo "Terraform e2e passed."

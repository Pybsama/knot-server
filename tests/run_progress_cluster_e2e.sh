#!/usr/bin/env bash
# E2E Progress Cluster Coordination Test for knot-server
# Validates multi-instance progress visibility and registry coherence.
#
# Scenarios covered:
# 1. Registry status coherence (BUG-1 fix)
# 2. No lost updates between instances (BUG-2 fix)
# 3. Cross-node progress visibility (BUG-3 fix)
# 4. Terminal coherence and cleanup
# 5. Batch endpoint indifferent access
# 6. A node that indexed a repository before reports another node's run of it,
#    not its own old one (#113)
# 7. A node drops its gauges of a repository that another node deleted and
#    registered again under the same id (#115)

# set -e
set -u

RED='\033[0;31m'
GREEN='\033[0;32m'
YELLOW='\033[1;33m'
CYAN='\033[0;36m'
NC='\033[0m'

SCRIPT_DIR="$(cd "$(dirname "${BASH_SOURCE[0]}")" && pwd)"
PROJECT_ROOT="$(cd "$SCRIPT_DIR/.." && pwd)"
# shellcheck source=lib/knot_server_bin.sh
source "$SCRIPT_DIR/lib/knot_server_bin.sh"
# shellcheck source=lib/e2e_db.sh
source "$SCRIPT_DIR/lib/e2e_db.sh"
SHARED_WORKSPACE="/tmp/knot-progress-e2e-$$"
SERVER_A_PORT=$((KNOT_E2E_SERVER_PORT + 3))
SERVER_A_PID=""
SERVER_B_PORT=$((KNOT_E2E_SERVER_PORT + 4))
SERVER_B_PID=""

NEO4J_URI="$E2E_NEO4J_URI"
NEO4J_USER="neo4j"
NEO4J_PASSWORD="e2e_test_password"
QDRANT_URL="$E2E_QDRANT_URL"

PASSED=0
FAILED=0

pass() {
    echo -e "${GREEN}PASS${NC} — $1"
    PASSED=$((PASSED + 1))
}

fail() {
    echo -e "${RED}FAIL${NC} — $1"
    FAILED=$((FAILED + 1))
}

assert_status() {
    local got="$1"
    local expected="$2"
    local msg="$3"
    if [ "$got" = "$expected" ]; then pass "$msg"; else fail "$msg (got: $got, expected: $expected)"; fi
}

cleanup() {
    local exit_code=$?
    echo -e "\n${YELLOW}Cleaning up...${NC}"
    if [ -n "$SERVER_A_PID" ] && kill -0 "$SERVER_A_PID" 2>/dev/null; then
        kill "$SERVER_A_PID" 2>/dev/null || true
        wait "$SERVER_A_PID" 2>/dev/null || true
    fi
    if [ -n "$SERVER_B_PID" ] && kill -0 "$SERVER_B_PID" 2>/dev/null; then
        kill "$SERVER_B_PID" 2>/dev/null || true
        wait "$SERVER_B_PID" 2>/dev/null || true
    fi
    cd "$SCRIPT_DIR"
    e2e_db_down
    #     # rm -rf "$SHARED_WORKSPACE" 2>/dev/null || true

    echo -e "\n========================================"
    if [ "$FAILED" -eq 0 ]; then
        echo -e "RESULTS: ${GREEN}${PASSED} passed${NC}, ${RED}0 failed${NC}"
        echo -e "========================================"
        # A setup step that exited non-zero (no binary, no database) fails too.
        exit "$exit_code"
    else
        echo -e "RESULTS: ${GREEN}${PASSED} passed${NC}, ${RED}${FAILED} failed${NC}"
        echo -e "========================================"
        exit 1
    fi
}
trap cleanup EXIT

start_server() {
    local port=$1
    local log_file=$2
    
    cd "$PROJECT_ROOT"
    
    KNOT_SERVER_PORT="$port" \
    KNOT_WORKSPACE_DIR="$SHARED_WORKSPACE" \
    KNOT_SERVER_NEO4J_URI="$NEO4J_URI" \
    KNOT_SERVER_NEO4J_USER="$NEO4J_USER" \
    KNOT_NEO4J_PASSWORD="$NEO4J_PASSWORD" \
    KNOT_SERVER_QDRANT_URL="$QDRANT_URL" \
    RUST_LOG=info \
    "$KNOT_SERVER_BIN" > "$log_file" 2>&1 &
    
    local pid=$!
    echo "$pid"
}

# --- Setup ---
echo -e "${YELLOW}Setting up E2E environment for Cluster Progress Coherence...${NC}"
cd "$PROJECT_ROOT"
knot_server_build_bin || exit 1
cd "$SCRIPT_DIR"

# Databases (tests/lib/e2e_db.sh)
e2e_db_start || exit 1

mkdir -p "$SHARED_WORKSPACE/repos"
SERVER_A_LOG="$SHARED_WORKSPACE/server_a.log"
SERVER_B_LOG="$SHARED_WORKSPACE/server_b.log"

FIXTURES_ROOT="$SHARED_WORKSPACE/fixtures"
mkdir -p "$FIXTURES_ROOT"

create_fixture_repo() {
    local name="$1"
    local bare="$FIXTURES_ROOT/$name.git"
    local tmp="$FIXTURES_ROOT/${name}-tmp"

    git init --bare "$bare" > /dev/null 2>&1
    rm -rf "$tmp"
    mkdir -p "$tmp"
    git clone "$bare" "$tmp" 2>/dev/null

    # Create lots of files to artificially delay indexing
    for i in {1..200}; do
        cat > "$tmp/Sample$i.java" <<EOF
public class Sample$i {
    public static void main(String[] args) {
        System.out.println("Hello $i");
    }
}
EOF
    done

    git -C "$tmp" add . > /dev/null
    git -C "$tmp" config user.email "test@example.com"
    git -C "$tmp" config user.name "Test User"
    git -C "$tmp" checkout -b main > /dev/null 2>&1 || true
    git -C "$tmp" commit -m "Initial commit" > /dev/null
    git -C "$tmp" push origin main 2>/dev/null

    rm -rf "$tmp"
}

# Push as many files again to it, so that its next sync takes a while.
grow_fixture_repo() {
    local bare="$FIXTURES_ROOT/$1.git"
    local tmp="$FIXTURES_ROOT/$1-tmp"
    git clone -q -b main "$bare" "$tmp"
    for i in {201..400}; do
        printf 'public class Sample%s {\n    public int more() {\n        return %s;\n    }\n}\n' "$i" "$i" > "$tmp/Sample$i.java"
    done
    git -C "$tmp" add .
    git -C "$tmp" -c user.email=test@example.com -c user.name="Test User" commit -qm "More files"
    git -C "$tmp" push -q origin main
    rm -rf "$tmp"
}

create_fixture_repo "alpha"
create_fixture_repo "beta"

echo -e "\n${CYAN}Starting Instance A (port $SERVER_A_PORT)...${NC}"
SERVER_A_PID=$(start_server "$SERVER_A_PORT" "$SERVER_A_LOG")
for i in {1..30}; do
    if curl -sf "http://localhost:$SERVER_A_PORT/api/health" > /dev/null 2>&1; then
        echo "Instance A is up."
        break
    fi
    if [ "$i" -eq 30 ]; then
        echo -e "${RED}Instance A failed to start${NC}"
        cat "$SERVER_A_LOG"
        exit 1
    fi
    sleep 2
done

echo -e "\n${CYAN}Starting Instance B (port $SERVER_B_PORT)...${NC}"
SERVER_B_PID=$(start_server "$SERVER_B_PORT" "$SERVER_B_LOG")
for i in {1..30}; do
    if curl -sf "http://localhost:$SERVER_B_PORT/api/health" > /dev/null 2>&1; then
        echo "Instance B is up."
        break
    fi
    if [ "$i" -eq 30 ]; then
        echo -e "${RED}Instance B failed to start${NC}"
        cat "$SERVER_B_LOG"
        exit 1
    fi
    sleep 2
done

BASE_A="http://localhost:$SERVER_A_PORT"
BASE_B="http://localhost:$SERVER_B_PORT"

# --- SCENARIO 1: Registry status coherence ---
echo -e "\n${CYAN}Scenario 1: Registry status coherence${NC}"
CREATE_RES=$(curl -s -X POST "$BASE_A/api/repos" \
    -H "Content-Type: application/json" \
    -d "{\"id\": \"alpha\", \"url\": \"$FIXTURES_ROOT/alpha.git\", \"auth_type\": \"ssh\"}")
echo "Create alpha on A: $CREATE_RES"

sleep 2

RAW_B=$(curl -s "$BASE_B/api/repos")
echo "RAW B RESPONSE: $RAW_B"
STATUS_B=$(echo "$RAW_B" | jq -r '.repositories[] | select(.id=="alpha") | .status')
if [ -n "$STATUS_B" ] && [ "$STATUS_B" != "null" ]; then
    pass "Node B lists 'alpha' without restarting (status: $STATUS_B)"
else
    fail "Node B lists 'alpha' without restarting (no alpha found in repos list)"
fi

# --- SCENARIO 2: No lost updates ---
echo -e "\n${CYAN}Scenario 2: No lost updates between instances${NC}"
curl -s -X POST "$BASE_A/api/repos" \
    -H "Content-Type: application/json" \
    -d "{\"id\": \"beta\", \"url\": \"$FIXTURES_ROOT/beta.git\", \"auth_type\": \"ssh\"}" > /dev/null

# A sync with nothing to index is over before node A can look at it.
grow_fixture_repo "alpha"
sleep 1
# Trigger A (for beta) and B (for alpha) concurrently
curl -s -X POST "$BASE_A/api/repos/beta/sync" > /dev/null &
PID_A=$!
curl -s -X POST "$BASE_B/api/repos/alpha/sync" > /dev/null &
PID_B=$!
wait $PID_A
wait $PID_B

# --- SCENARIO 3 & 4 & 5: Cross-node progress visibility, Cleanup, Batch ---
echo -e "\n${CYAN}Scenario 3-5: Cross-node progress & batch access${NC}"

# Loop while both are still not indexed
SEEN_NONZERO_ON_A=0

for i in {1..90}; do
    PROG_BATCH_A=$(curl -s "$BASE_A/api/progress")
    PROG_BATCH_B=$(curl -s "$BASE_B/api/progress")
    
    # Ensure they agree on status for alpha
    STATUS_ALPHA_A=$(echo "$PROG_BATCH_A" | jq -r '.repos[] | select(.repo_id=="alpha") | .status')
    STATUS_ALPHA_B=$(echo "$PROG_BATCH_B" | jq -r '.repos[] | select(.repo_id=="alpha") | .status')
    if [ "$STATUS_ALPHA_A" != "$STATUS_ALPHA_B" ]; then
        # They might be momentarily out of sync, just continue polling
        sleep 0.5
        continue
    fi
    
    STAGE_ALPHA_A=$(echo "$PROG_BATCH_A" | jq -r '.repos[] | select(.repo_id=="alpha") | .stage')
    STAGE_ALPHA_B=$(echo "$PROG_BATCH_B" | jq -r '.repos[] | select(.repo_id=="alpha") | .stage')

    # A completed run of a repository being indexed is an old one of node A (#113).
    if [ "$STATUS_ALPHA_A" = "indexing" ] && [ -n "$STAGE_ALPHA_A" ] &&
        [ "$STAGE_ALPHA_A" != "idle" ] && [ "$STAGE_ALPHA_A" != "completed" ]; then
        SEEN_NONZERO_ON_A=1
    fi
    # debugging log
    # echo "Poll: A=$STAGE_ALPHA_A, B=$STAGE_ALPHA_B"
    
    if [ "$STATUS_ALPHA_A" == "indexed" ]; then
        break
    fi
    sleep 0.5
done

if [ $SEEN_NONZERO_ON_A -eq 1 ]; then pass "Node A reported live progress for a repo indexed by B (cross-node)"; else fail "Node A never saw live progress from B"; fi

# Ensure batch endpoints correctly match terminal state
for i in {1..60}; do
    PROG_BATCH_A=$(curl -s "$BASE_A/api/progress")
    FINAL_STATUS_A=$(echo "$PROG_BATCH_A" | jq -r '.repos[] | select(.repo_id=="alpha") | .status')
    if [ "$FINAL_STATUS_A" = "indexed" ]; then
        break
    fi
    sleep 0.5
done
if [ "$FINAL_STATUS_A" = "indexed" ]; then
    pass "Node A sees terminal batch status as indexed"
else
    fail "Node A sees terminal batch status as indexed (last observed: $FINAL_STATUS_A)"
fi

for i in {1..60}; do
    PROG_BATCH_B=$(curl -s "$BASE_B/api/progress")
    FINAL_STATUS_B=$(echo "$PROG_BATCH_B" | jq -r '.repos[] | select(.repo_id=="alpha") | .status')
    if [ "$FINAL_STATUS_B" = "indexed" ]; then
        break
    fi
    sleep 0.5
done
if [ "$FINAL_STATUS_B" = "indexed" ]; then
    pass "Node B sees terminal batch status as indexed"
else
    fail "Node B sees terminal batch status as indexed (last observed: $FINAL_STATUS_B)"
fi

# The progress persister removes the snapshot asynchronously after
# the worker signals cancel. Give it a generous window and keep polling
# the batch endpoints while waiting: a transient re-index cycle (the
# forced sync in Scenario 2 can requeue alpha on the other node) may
# legitimately re-create the snapshot after both nodes first reported
# `indexed`, and the file only disappears once that run completes.
LAST_STATUS_A="unknown"
LAST_STATUS_B="unknown"
SNAPSHOT_GONE=0
for i in {1..30}; do
    LAST_STATUS_A=$(curl -s "$BASE_A/api/progress" | jq -r '.repos[] | select(.repo_id=="alpha") | .status')
    LAST_STATUS_B=$(curl -s "$BASE_B/api/progress" | jq -r '.repos[] | select(.repo_id=="alpha") | .status')
    if [ ! -f "$SHARED_WORKSPACE/progress/alpha.json" ]; then
        SNAPSHOT_GONE=1
        break
    fi
    sleep 0.5
done

if [ "$SNAPSHOT_GONE" -eq 1 ]; then
    pass "Snapshot file removed on completion"
else
    fail "Snapshot file still exists (A: $LAST_STATUS_A, B: $LAST_STATUS_B)"
fi

# --- SCENARIO 6: a repository that both nodes have run (#113) ---
echo -e "\n${CYAN}Scenario 6: A node that indexed a repository before reports another node's run of it${NC}"
GROWN="$FIXTURES_ROOT/grown"
# grown_files <first> <last>: files of a working tree, with four functions each.
grown_files() {
    local i j
    mkdir -p "$GROWN"
    for i in $(seq "$1" "$2"); do
        for j in 1 2 3 4; do printf 'def grown_%s_%s():\n    return %s\n\n\n' "$i" "$j" "$j"; done > "$GROWN/f$i.py"
    done
}
grown_indexed() {
    for _ in {1..240}; do
        [ "$(curl -s "$1/api/repos/grown" | jq -r .status)" = indexed ] && return 0
        sleep 0.5
    done
    return 1
}
register_grown() {
    curl -s -o /dev/null -X POST "$1/api/repos" -H "Content-Type: application/json" -d "{\"url\": \"$GROWN\"}"
}
progress_of_grown() {
    curl -s "$1/api/repos/grown/progress" | jq -r '"\(.status) \(.stage) \(.total_files)"'
}
grown_files 1 3
register_grown "$BASE_A"
grown_indexed "$BASE_A" || fail "Node A indexes the repository"
assert_status "$(progress_of_grown "$BASE_A")" "indexed completed 3" "Node A reports the run it has just made"
BEFORE=$(curl -s "$BASE_A/api/repos/grown" | jq -r .last_indexed)
grown_files 4 400
sleep 1 # last_indexed has a 1 s granularity
curl -s -o /dev/null -X POST "$BASE_B/api/repos/grown/sync"
LIVE_ON_A=0
STALE_ON_A=0
for _ in {1..600}; do
    PROGRESS_A=$(progress_of_grown "$BASE_A")
    case "$PROGRESS_A" in
        "indexing completed 3") STALE_ON_A=$((STALE_ON_A + 1)) ;;
        "indexing "*" 397") LIVE_ON_A=$((LIVE_ON_A + 1)) ;;
    esac
    LAST=$(curl -s "$BASE_B/api/repos/grown" | jq -r 'select(.status == "indexed") | .last_indexed')
    if [ -n "$LAST" ] && [ "$LAST" != "$BEFORE" ]; then break; fi
    sleep 0.1
done
if [ "$LIVE_ON_A" -gt 0 ] && [ "$STALE_ON_A" -eq 0 ]; then
    pass "Node A reported the run of node B while it went on"
else
    fail "Node A reported the run of node B while it went on (live: $LIVE_ON_A, its own old run: $STALE_ON_A)"
fi
# The snapshot that node A read is removed a moment after the run.
for _ in {1..20}; do
    [ "$(progress_of_grown "$BASE_A")" = "indexed completed 397" ] || break
    sleep 0.5
done
assert_status "$(progress_of_grown "$BASE_A")" "indexed idle 0" "Node A does not report its own old run after it"
assert_status "$(progress_of_grown "$BASE_B")" "indexed completed 397" "Node B reports the run it has made"
assert_status "$(curl -s "$BASE_A/api/progress" | jq -r '.repos[] | select(.repo_id == "grown") | .stage')" "idle" \
    "The batch route of node A agrees"

# --- SCENARIO 7: a repository deleted and registered again on another node (#115) ---
echo -e "\n${CYAN}Scenario 7: A node drops the gauges of a registration that another node replaced${NC}"
grown_gauges() {
    curl -s "$1/metrics" | grep -c '^knot_indexing_\(total_files\|last_success_timestamp_seconds\){[^}]*repo_id="grown"'
}
assert_status "$(grown_gauges "$BASE_A")" "2" "Node A exports the gauges of the run it made"
curl -s -o /dev/null -X DELETE "$BASE_B/api/repos/grown"
rm -rf "$GROWN"
grown_files 1 2
register_grown "$BASE_B"
grown_indexed "$BASE_B" || fail "Node B indexes the new registration"
assert_status "$(grown_gauges "$BASE_A")" "0" "Node A exports none for the registration made since"
assert_status "$(grown_gauges "$BASE_B")" "2" "Node B exports those of its own run"

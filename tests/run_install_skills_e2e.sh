#!/usr/bin/env bash
# E2E tests of scripts/install-admin-skills.sh, each in a HOME and a project of
# its own. Unlike the other suites, it needs no server and no databases.
#
# Scenario:
#   A. What the old installer wrote (.knot-server-agent-skills.sh) is deleted
#      once the new skills are there, and the user's own files that mention
#      knot-server stay (#116).
#   B. With nothing but such files of the user's, nothing is deleted, by
#      --uninstall neither. An extraction directory of the old installer with a
#      file of the user's in it stays whole (#116).
#   C. An opencode.json edited twice in one run has two backups, the first of
#      them the file as it was (#117).

set -e
set -u

RED='\033[0;31m'
GREEN='\033[0;32m'
CYAN='\033[0;36m'
NC='\033[0m'

SCRIPT_DIR="$(cd "$(dirname "${BASH_SOURCE[0]}")" && pwd)"
INSTALLER="$SCRIPT_DIR/../scripts/install-admin-skills.sh"
TMP=$(mktemp -d)
trap 'rm -rf "$TMP"' EXIT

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

# expect_files <there|gone> <what> <file>...: whether each file exists.
expect_files() {
    local want="$1" what="$2" file wrong=""
    shift 2
    for file in "$@"; do
        if [ -e "$file" ]; then [ "$want" = there ] || wrong="$wrong $file"
        else [ "$want" = gone ] || wrong="$wrong $file"; fi
    done
    if [ -z "$wrong" ]; then pass "$what"; else fail "$what (not $want:$wrong)"; fi
}

# new_home <name>: an empty HOME with a project in it, the current directory.
new_home() {
    export HOME="$TMP/$1"
    mkdir -p "$HOME/project"
    cd "$HOME/project"
}

install_skills() {
    bash "$INSTALLER" "$@" < /dev/null > "$HOME/install.log" 2>&1 ||
        fail "the installer succeeds: $(tail -3 "$HOME/install.log")"
}

# put <file> <line>...: a file with these lines.
put() {
    mkdir -p "$(dirname "$1")"
    printf '%s\n' "${@:2}" > "$1"
}

# What the old installer wrote, by the lines every version of it began with.
put_old_index() {
    put "$1" --- 'name: index' 'description: Register and index the current repository in knot-server' ---
}
put_old_toml() {
    put "$1" 'description = "Register or re-index the current repository in knot-server"' 'prompt = """' '"""'
}

NEW_SKILLS=(knot-server-repos/SKILL.md knot-server-ops/SKILL.md knot-server-index/SKILL.md)

echo -e "${CYAN}Test A: an old installation is replaced, next to the user's own files${NC}"
new_home upgraded
FLAT="$HOME/.agents/skills"
OLD=("$FLAT/search.md" "$FLAT/graph.md" "$FLAT/repos.md" "$FLAT/index.md"
    "$HOME/.config/opencode/skills/knot-server-search" "$HOME/.config/opencode/commands/index.md"
    "$HOME/.gemini/commands/index.toml" "$PWD/.knot-server-agent-skills")
put "$FLAT/search.md" '# Knot-Server Search: Semantic Code Discovery' '' 'curl ...'
put "$FLAT/graph.md" '# Knot-Server Graph: Entity Relationship Subgraphs'
put "$FLAT/repos.md" '# Knot-Server Repos: Repository Lifecycle Management'
put_old_index "$FLAT/index.md"
put "$HOME/.config/opencode/skills/knot-server-search/SKILL.md" --- 'name: knot-server-search' ---
put_old_index "$HOME/.config/opencode/commands/index.md"
put_old_toml "$HOME/.gemini/commands/index.toml"
put .knot-server-agent-skills/deps.md '# Knot-Server Deps: Repository Dependency Graph'
put_old_toml .knot-server-agent-skills/commands/index.toml
MINE=("$FLAT/workflows.md" "$FLAT/deps.md" "$PWD/.opencode/commands/index.md")
put "${MINE[0]}" 'My weekly workflows. Ask the team which knot-server we use.'
put "${MINE[1]}" '# Deps' '' 'See "# Knot-Server Deps: Repository Dependency Graph" in the knot-server docs.'
put "${MINE[2]}" --- 'description: Index this project in our knot-server' --- 'curl ...'
install_skills --dry-run
expect_files there "--dry-run deletes nothing" "${OLD[@]}" "${MINE[@]}"
install_skills
expect_files gone "what the old installer wrote is deleted" "${OLD[@]}"
expect_files there "the user's files that mention knot-server stay" "${MINE[@]}"
expect_files there "the new skills are where the old ones were" \
    "${NEW_SKILLS[@]/#/$FLAT/}" "${NEW_SKILLS[@]/#/$HOME/.config/opencode/skills/}"

echo -e "\n${CYAN}Test B: files of the user's alone are no old installation${NC}"
new_home untouched
MINE=("$HOME/.agents/skills/workflows.md" "$HOME/.config/opencode/commands/index.md"
    "$HOME/.gemini/commands/index.toml" "$PWD/.knot-server-agent-skills/mine.md"
    "$PWD/.knot-server-agent-skills/search.md")
for FILE in "${MINE[@]:0:4}"; do put "$FILE" 'Our knot-server is on the build machine.'; done
put "${MINE[4]}" '# Knot-Server Search: Semantic Code Discovery'
install_skills
if grep -q "No previous installation found" "$HOME/install.log"; then
    pass "the skills are installed as for the first time"
else
    fail "the skills are installed as for the first time: $(cat "$HOME/install.log")"
fi
expect_files there "the user's files stay" "${MINE[@]}"
expect_files there "the skills are installed" "${NEW_SKILLS[@]/#/$HOME/.agents/skills/}" "${NEW_SKILLS[@]/#/$HOME/.claude/skills/}"
install_skills --uninstall
expect_files gone "--uninstall removes the skills" "${NEW_SKILLS[@]/#/$HOME/.agents/skills/}"
expect_files there "and leaves the user's files" "${MINE[@]}"

echo -e "\n${CYAN}Test C: each edit of an opencode.json has its backup${NC}"
new_home backups
CONFIG="$HOME/.config/opencode/opencode.json"
put "$CONFIG" '{"skills": {"knot-server-search": {"location": "file:///x/.knot-server-agent-skills/search.md"}},' \
    ' "permissions": [{"action": "skill", "resource": "knot-server-*", "effect": "deny"}]}'
cp "$CONFIG" "$HOME/original.json"
install_skills --permissions allow
BACKUPS=("$CONFIG".bak-*)
if [ "${#BACKUPS[@]}" -eq 2 ]; then pass "two edits leave two backups"; else fail "two edits leave two backups (${BACKUPS[*]})"; fi
FIRST=$(sed -n 's/.*(backup: \(.*\))$/\1/p' "$HOME/install.log" | head -1)
if cmp -s "$FIRST" "$HOME/original.json"; then
    pass "the first one named is the file as it was"
else
    fail "the first one named is the file as it was: $(cat "$FIRST" 2>&1)"
fi
EDITED=$(jq -c '[.skills, .permissions[0].effect]' "$CONFIG")
if [ "$EDITED" = '[null,"allow"]' ]; then pass "both edits are in the file"; else fail "both edits are in the file ($EDITED)"; fi

echo ""
echo -e "  Passed: ${GREEN}$PASSED${NC}"
echo -e "  Failed: ${RED}$FAILED${NC}"
if [ "$FAILED" -gt 0 ]; then
    echo -e "\n${RED}Some tests FAILED${NC}"
    exit 1
fi
echo -e "\n${GREEN}All admin skills installer tests PASSED${NC}"

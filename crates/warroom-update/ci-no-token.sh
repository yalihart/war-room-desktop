#!/bin/bash
# CI guard: no token or private URL in client source, and no test seam in a release build.
# Run from the repository root. Exit 1 on any hit.
set -u
fail=0
if grep -rnE 'ghp_|github_pat_|UPDATE_TOKEN|gho_[A-Za-z0-9]|Authorization: *(token|Bearer)' crates --include=*.rs --include=*.toml --include=*.slint \
     --exclude-dir=target | grep -v 'ci-no-token.sh' | grep -v '^crates/warroom-update/tests/'; then
  echo "token-like string in client source"; fail=1
fi
if grep -rnE 'api\.github\.com/repos/[^"]*/(contents|git)|raw\.githubusercontent|x-access-token' crates --include=*.rs --exclude-dir=target; then
  echo "private-repo URL form in client source"; fail=1
fi
if cargo +1.95.0 tree -p warroom --release -e features 2>/dev/null | grep -q 'update-mock'; then
  echo "update-mock is enabled in the default release feature set"; fail=1
fi
[ $fail = 0 ] && echo "ci-no-token: clean"
exit $fail

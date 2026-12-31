#!/bin/sh
# Delete the SDKs GitHub's Linux image carries and this repository never uses,
# so that `task ci` and the steps after it fit on the runner's disk.
#
# The same paths hold a developer's own SDKs on another machine, so this runs
# on a GitHub-hosted Linux runner, whose disk is thrown away, and nowhere else.
set -eu

if [ "${GITHUB_ACTIONS:-}" != true ] ||
    [ "${RUNNER_ENVIRONMENT:-}" != github-hosted ] ||
    [ "$(uname -s)" != Linux ]; then
    echo "free_runner_disk: refused: this is not a GitHub-hosted Linux runner" >&2
    exit 2
fi

df -h /
sudo rm -rf /usr/local/lib/android /usr/local/.ghcup /opt/hostedtoolcache/CodeQL
df -h /

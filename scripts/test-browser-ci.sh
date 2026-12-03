#!/usr/bin/env bash
# The caller has verified the pinned archive's SHA-256. Both browser sandbox
# layers stay enabled; only install a userns profile if the initial launch fails
# with Chromium's namespace diagnostic on an AppArmor-restricted Linux runner.
set -euo pipefail
browser=$1
binary=$2
if [[ $(uname -s) != Linux ]]; then
    exec python3 scripts/test-packed-web.py "$binary" --chrome "$browser"
fi

# The runner's Google Chrome SUID helper is installed without mode 4755.
# Use the pinned browser's own namespace and seccomp sandboxes.
unset CHROME_DEVEL_SANDBOX
diagnostic="$RUNNER_TEMP/tenon-chromium-stderr"
if python3 scripts/test-packed-web.py --probe-chrome --chrome "$browser" 2>"$diagnostic"; then
    exec python3 scripts/test-packed-web.py "$binary" --chrome "$browser"
fi
cat "$diagnostic" >&2
if [[ $(sysctl -n kernel.apparmor_restrict_unprivileged_userns 2>/dev/null) != 1 ]] ||
    ! grep -Eiq 'no usable sandbox|failed to move to new namespace.*operation not permitted|failed to create.*namespace.*operation not permitted' "$diagnostic"; then
    exit 1
fi

# Attach the allow rule to one root-owned executable and its root-owned libraries.
install_dir=$(sudo mktemp -d /opt/tenon-chromium.XXXXXXXX)
profile="$RUNNER_TEMP/tenon-ci-chromium.apparmor"
sudo cp -R "$(dirname "$browser")/." "$install_dir"
sudo chown -R root:root "$install_dir"
sudo chmod -R go-w "$install_dir"
sudo chmod 755 "$install_dir"
browser="$install_dir/chrome-headless-shell"
cat >"$profile" <<PROFILE
abi <abi/4.0>,
include <tunables/global>
profile tenon-ci-chromium "$browser" flags=(unconfined) {
  userns,
}
PROFILE
sudo apparmor_parser -a "$profile"
trap 'sudo apparmor_parser -R "$profile"; sudo rm -rf -- "$install_dir"' EXIT
python3 scripts/test-packed-web.py --probe-chrome --chrome "$browser"
python3 scripts/test-packed-web.py "$binary" --chrome "$browser"

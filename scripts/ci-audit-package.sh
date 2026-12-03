#!/usr/bin/env bash
# CI provisions the pinned scanner and DB; execution reads only local inputs.
set -euo pipefail
package=$1
report=$2
case "$(uname -s)/$(uname -m)" in
    Darwin/arm64) platform=aarch64-apple-darwin; digest=84101204e5b8013c9a8d7251766aebdef3e7fa1a3ef040cde44d65b48b8c4056 ;;
    Darwin/x86_64) platform=x86_64-apple-darwin; digest=845ec02452dd233c292be887700ac99a38a697299423081ee0d8ea1a0c961464 ;;
    Linux/x86_64) platform=x86_64-unknown-linux-gnu; digest=b77993532b253fcbf550996d7716465ec3d734d4e74e7f87bfb65a19add0fb59 ;;
    *) exit 2 ;;
esac
scanner_dir=$(mktemp -d "$RUNNER_TEMP/tenon-audit.XXXXXXXX")
trap 'rm -rf -- "$scanner_dir"' EXIT
name="cargo-audit-$platform-v0.23.0.tgz"
gh release download cargo-audit/v0.23.0 -R rustsec/rustsec -p "$name" -D "$scanner_dir"
echo "$digest  $scanner_dir/$name" | shasum -a 256 -c -
tar -xzf "$scanner_dir/$name" -C "$scanner_dir"
scanner=$(find "$scanner_dir" -type f -name cargo-audit)
test -x "$scanner"
revision=181bf75f2fc981102dbe7e47bd398bf2048cb57d
git init -q "$scanner_dir/db"
git -C "$scanner_dir/db" fetch --quiet --depth=1 https://github.com/RustSec/advisory-db "$revision"
git -C "$scanner_dir/db" checkout --quiet --detach FETCH_HEAD
test "$(git -C "$scanner_dir/db" rev-parse HEAD)" = "$revision"
python3 "$(dirname "$0")/audit-release.py" "$package" --db "$scanner_dir/db" --scanner "$scanner" --output "$report"

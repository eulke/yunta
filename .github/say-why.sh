# Temporary: the box of one test, by hand, and what the kernel denied in it.
set +e +o pipefail
cd "$GITHUB_WORKSPACE/crates/sandbox" || exit 1
t=$(ls -t ../../target/debug/build/yunta-sandbox/*/out/sandbox_contract-* | grep -v '\.d$' | head -1)
PATH=/usr/bin:/bin git --version
for i in 1 2 3; do
  "$t" > /tmp/out.txt 2>&1
  echo "== run $i"; grep -E '^test result|FAILED$' /tmp/out.txt
done
sed -n '/^failures:/,$p' /tmp/out.txt | cut -c1-1200 | head -60

temp=$(cd "$(getconf DARWIN_USER_TEMP_DIR)" && pwd -P)
cache=$(cd "$(getconf DARWIN_USER_CACHE_DIR)" && pwd -P)
work=$(mktemp -d /tmp/box.XXXXXX); work=$(cd "$work" && pwd -P)
xcode=$(xcode-select -p)
base() {
  echo '(version 1)'; echo '(allow default)'; echo '(deny network*)'; echo '(deny file-write*)'
  echo '(allow file-write* (literal "/dev/null"))'; echo '(allow file-write* (literal "/dev/dtracehelper"))'
  echo "(allow file-write* (subpath \"$work\"))"
  for op in file-read-data file-read-metadata; do echo "(deny $op (subpath \"/private/var\"))"; done
  for p in /private/var/db/timezone /private/var/db/xcode_select_link /private/var/select "$temp/xcrun_db"; do
    for op in file-read-data file-read-metadata; do echo "(allow $op (subpath \"$p\"))"; done
  done
  d=$temp; while [ "$d" != / ]; do echo "(allow file-read-metadata (literal \"$d\"))"; d=$(dirname "$d"); done
  echo '(allow file-read-metadata (literal "/private/var/db"))'
}
box() { # name, more rules, more env..., -- command
  name=$1; rules=$2; shift 2
  { base; echo "$rules"; } > "$work/box.sb"
  echo "== $name"
  start=$(perl -MTime::HiRes=time -e 'print time')
  env -i PATH=/usr/bin:/bin HOME="$work" TMPDIR="$work" "$@" > /tmp/said.txt 2>&1
  echo "exit $? after $(perl -MTime::HiRes=time -e "printf '%.2f', time-$start") s"; cut -c1-500 /tmp/said.txt | head -"${LINES_SHOWN:-8}"
}
in_box="sandbox-exec -f $work/box.sb /bin/sh -c"
box 'xcode-select' '' $in_box 'xcode-select --print-path'
box 'date' '' $in_box 'date +%Z'
box 'git, as the box is' '' $in_box 'git --version'
LINES_SHOWN=30 box 'git, telling its log' '' xcrun_log=1 xcrun_verbose=1 $in_box 'git --version'
box 'git, writing the list' "(allow file-write* (literal \"$temp/xcrun_db\"))" $in_box 'git --version'
box 'git, reading the whole temporary directory' "(allow file-read-data file-read-metadata (subpath \"$temp\"))" $in_box 'git --version'
box 'git, reading the whole cache directory' "(allow file-read-data file-read-metadata (subpath \"$cache\"))" $in_box 'git --version'
box 'git, reading all of var' '(allow file-read-data file-read-metadata (subpath "/private/var"))' $in_box 'git --version'
cp "$temp/xcrun_db" "$work/its_own"
box 'git, with a list of its own' '' xcrun_db="$work/its_own" $in_box 'git --version'
box 'git, told where Xcode is' '' DEVELOPER_DIR="$xcode" $in_box 'git --version'
box 'python3' '' $in_box 'python3 --version'
box 'git, again' '' $in_box 'git --version'
echo '== the list'; strings -a "$temp/xcrun_db" | grep -vE '^.{0,6}$' | cut -c1-220 | sort -u | head -40
echo '== denied by the kernel'
sudo log show --last 3m --style compact --predicate 'eventMessage CONTAINS "deny("' 2>/dev/null \
  | sed -E 's/^.*(Sandbox: )/\1/; s/\([0-9]+\)/()/' | grep -v 'network-' | sort | uniq -c | sort -rn | cut -c1-260 | head -70
exit 1

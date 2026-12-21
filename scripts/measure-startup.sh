#!/usr/bin/env bash
# Cold start to first frame of the release bundle.
# Usage: scripts/measure-startup.sh [runs, at least 5]
#
# startup_ms  in-app: kernel process start -> first frame submitted
# wall_ms     external: just before fork/exec -> that line read from stderr
#
# Run 1 is as cold as an unprivileged script can make it: a fresh APFS clone
# (new file identity, so no cached pages and a new code-signature check) and no
# Metal shader cache for this app. Not controlled: system frameworks, the dyld
# shared cache, fonts and the window server stay warm; `purge` needs root.
# The other runs reuse the clone and are warm.
set -euo pipefail

project_dir="$(cd "$(dirname "${BASH_SOURCE[0]}")/.." && pwd)"
bundle="$project_dir/target/release/Yapper.app"
runs="${1:-6}"
if ! [[ "$runs" =~ ^[0-9]+$ ]] || (( runs < 5 )); then
  echo "Minstens 5 runs" >&2
  exit 2
fi
if [[ ! -x "$bundle/Contents/MacOS/t3-voice" ]]; then
  echo "Bundle ontbreekt: draai eerst scripts/build-app.sh" >&2
  exit 1
fi

source "$project_dir/scripts/identity.sh"
bundle_id="$(plutil -extract CFBundleIdentifier raw "$bundle/Contents/Info.plist")"
if ! valid_identifier "$bundle_id"; then
  echo "Ongeldige bundle-ID, cache blijft behouden." >&2
  exit 2
fi

work="$(mktemp -d "$project_dir/target/measure.XXXXXX")"
trap 'rm -rf "$work"' EXIT
cp -cR "$bundle" "$work/Yapper.app"
cache_dir="$(getconf DARWIN_USER_CACHE_DIR)"
rm -rf "${cache_dir:?}/$bundle_id/com.apple.metal"

echo "load: $(sysctl -n vm.loadavg)"
/usr/bin/perl - "$work/Yapper.app/Contents/MacOS/t3-voice" "$runs" <<'PERL'
use strict;
use warnings;
use Time::HiRes qw(time sleep);

my ($exe, $runs) = @ARGV;
my (@app, @wall, $pid);
$SIG{ALRM} = sub {
    kill 'KILL', $pid if $pid;
    die "Geen eerste frame binnen 30 s (scherm vergrendeld of venster bedekt?)\n";
};

sub median {
    my @v = sort { $a <=> $b } @_;
    return @v % 2 ? $v[$#v / 2] : ($v[@v / 2 - 1] + $v[@v / 2]) / 2;
}

printf "%-10s %12s %12s\n", 'run', 'startup_ms', 'wall_ms';
for my $run (1 .. $runs) {
    pipe(my $read, my $write) or die "pipe: $!";
    alarm 30;
    my $start = time;
    $pid = fork // die "fork: $!";
    if (!$pid) {
        close $read;
        open STDERR, '>&', $write or die "stderr: $!";
        exec { $exe } $exe, '--startup-bench' or die "exec: $!";
    }
    close $write;
    my ($app, $wall);
    while (my $line = <$read>) {
        if ($line =~ /^startup_ms=([\d.]+)$/) {
            ($app, $wall) = ($1, (time - $start) * 1000);
        } else {
            print STDERR $line;
        }
    }
    waitpid $pid, 0;
    alarm 0;
    die "Run $run: exitstatus $?, geen geldige meting\n" if $? || !defined $app;
    push @app, $app;
    push @wall, $wall;
    printf "%-10s %12.1f %12.1f\n", $run == 1 ? '1 (koud)' : $run, $app, $wall;
    sleep 0.5;
}
printf "%-10s %12.1f %12.1f\n", 'mediaan', median(@app), median(@wall);
PERL

use strict;
use warnings;
use Cwd qw(realpath);
use File::Copy qw(copy);
use File::Spec;
use File::Temp qw(tempdir);
use FindBin qw($Bin);
use Test::More;

my $script = File::Spec->catfile($Bin, '..', 'perl', 'pride-launch.pl');
require $script;

# Isolate tests from host environment overrides.
local $ENV{PRIDE_INPUT_ROOT};
local $ENV{PRIDE_LOG_DIR};
local $ENV{PRIDE_EXPORTER};

# 1. Per-GUID log path stays outside the installation directory (supports read-only installs).
my $log_dir_guard = tempdir(CLEANUP => 1);
my $log_dir = realpath($log_dir_guard);
{
    local $ENV{PRIDE_LOG_DIR} = $log_dir;
    is(
        resolve_log_path('job_42', '1.2.3'),
        File::Spec->catfile($log_dir, 'pride-launch-job_42.log'),
        'places GUID-scoped log under PRIDE_LOG_DIR instead of install dir'
    );
    is(
        resolve_log_path('../bad'),
        File::Spec->catfile($log_dir, 'pride-launch.log'),
        'falls back to generic log filename for invalid GUID'
    );
}

# 2. Rejects missing positional arguments.
eval { run_trampoline(tempdir(CLEANUP => 1), 'only-guid'); };
like($@, qr/Usage:/, 'rejects invocation with fewer than 2 arguments');

# 3. Rejects missing runner/manifest files cleanly.
my $empty_dir = tempdir(CLEANUP => 1);
eval { run_trampoline($empty_dir, 'job_1', '1.2.3'); };
like($@, qr/Required runner not found/, 'fails fast when pride-runner is absent');

# 4. Forwards exact argument vector with '--' flag terminator.
my $bundle_dir = tempdir(CLEANUP => 1);
my $manifest = File::Spec->catfile($bundle_dir, 'app.toml');
open my $mf, '>', $manifest or die "Cannot write $manifest: $!";
print {$mf} "id = \"probe\"\n";
close $mf;

my $runner_name = $^O eq 'MSWin32' ? 'pride-runner.exe' : 'pride-runner';
my $runner_path = File::Spec->catfile($bundle_dir, $runner_name);
my $capture_path = File::Spec->catfile($bundle_dir, 'captured_args.txt');

SKIP: {
    skip 'Unix executable stub test skipped on MSWin32', 2 if $^O eq 'MSWin32';
    open my $rf, '>', $runner_path or die "Cannot write $runner_path: $!";
    print {$rf} "#!$^X\n";
    print {$rf} "open my \$out, '>', '$capture_path' or die \$!;\n";
    print {$rf} "print {\$out} join(\"\\n\", \@ARGV), \"\\n\";\n";
    print {$rf} "close \$out;\n";
    close $rf;
    chmod 0755, $runner_path or die "chmod failed: $!";

    my $rc = run_trampoline($bundle_dir, 'guid-42', '1.2.3,1.2.4', 'mode=fast');
    is($rc, 0, 'trampoline returns 0 when runner exits 0');

    open my $cf, '<', $capture_path or die "Cannot read $capture_path: $!";
    my @received = map { chomp; $_ } <$cf>;
    close $cf;
    is_deeply(
        \@received,
        ['run', '--manifest', $manifest, '--', 'guid-42', '1.2.3,1.2.4', 'mode=fast'],
        'trampoline forwards manifest, -- terminator, GUID, UID list, and options verbatim'
    );
}

# 5. Perl default input root and 64-char GUID cap match Rust pride-core constants.
{
    open my $pf, '<', $script or die "Cannot read $script: $!";
    local $/;
    my $perl_src = <$pf>;
    close $pf;

    my $rust_lib = File::Spec->catfile($Bin, '..', 'crates', 'pride-core', 'src', 'lib.rs');
    open my $rf, '<', $rust_lib or die "Cannot read $rust_lib: $!";
    my $rust_src = <$rf>;
    close $rf;

    my ($perl_root) = $perl_src =~ /\$DEFAULT_PRIDE_INPUT_ROOT\s*=\s*'([^']+)'/;
    my ($rust_root) = $rust_src =~ /DEFAULT_PRIDE_INPUT_ROOT:\s*&str\s*=\s*r"([^"]+)"/;
    ok(defined $perl_root && defined $rust_root, 'extracted DEFAULT_PRIDE_INPUT_ROOT from Perl and Rust');
    is(lc($perl_root), lc($rust_root), 'Perl and Rust DEFAULT_PRIDE_INPUT_ROOT match case-insensitively');

    my ($rust_max_guid) = $rust_src =~ /MAX_GUID_LEN:\s*usize\s*=\s*(\d+)/;
    is($rust_max_guid, 64, 'Rust MAX_GUID_LEN is 64');
    is(safe_guid_from_args('a' x 64), 'a' x 64, 'Perl accepts 64-char GUID');
    ok(!defined safe_guid_from_args('a' x 65), 'Perl rejects 65-char GUID');
}

# 6. PRIDE_INPUT_ROOT override, --input-root forwarding, and UTC timestamp formatting.
{
    my $custom_root_guard = tempdir(CLEANUP => 1);
    my $custom_root = realpath($custom_root_guard);
    local $ENV{PRIDE_LOG_DIR};
    local $ENV{PRIDE_INPUT_ROOT} = $custom_root;
    is(
        resolve_log_path('job_99', '1.2.3'),
        File::Spec->catfile($custom_root, 'job_99', 'pride-launch.log'),
        'uses PRIDE_INPUT_ROOT/<guid>/pride-launch.log when PRIDE_INPUT_ROOT is set'
    );
    like(utc_timestamp(), qr/\A\d{4}-\d{2}-\d{2}T\d{2}:\d{2}:\d{2}Z\z/, 'utc_timestamp emits ISO-8601 UTC');
    SKIP: {
        skip 'Unix executable stub test skipped on MSWin32', 2 if $^O eq 'MSWin32';
        is(run_trampoline($bundle_dir, 'job_99', '1.2.3'), 0, 'trampoline forwards PRIDE_INPUT_ROOT');
        open my $cf2, '<', $capture_path or die "Cannot read $capture_path: $!";
        my @got2 = map { chomp; $_ } <$cf2>;
        close $cf2;
        is_deeply(
            \@got2,
            ['run', '--manifest', $manifest, '--input-root', $custom_root, '--', 'job_99', '1.2.3'],
            'passes --input-root to pride-runner whenever PRIDE_INPUT_ROOT is set'
        );
    }
}

# 7. Refuses symbolic links on PRIDE_LOG_DIR, linked ancestors, and launch log files.
SKIP: {
    skip 'Unix symlink test skipped on MSWin32', 4 if $^O eq 'MSWin32';
    my $base_guard = tempdir(CLEANUP => 1);
    my $base = realpath($base_guard);
    my $real_dir = File::Spec->catdir($base, 'real');
    mkdir $real_dir or die "mkdir failed: $!";
    my $link_dir = File::Spec->catdir($base, 'link_dir');
    symlink($real_dir, $link_dir) or die "symlink failed: $!";

    {
        local $ENV{PRIDE_LOG_DIR} = $link_dir;
        eval { resolve_log_path('job_sym', '1.2.3'); };
        like($@, qr/Symbolic link refused/, 'refuses symlinked PRIDE_LOG_DIR');
    }
    {
        local $ENV{PRIDE_LOG_DIR} = File::Spec->catdir($link_dir, 'nested', 'logs');
        eval { resolve_log_path('job_anc', '1.2.3'); };
        like($@, qr/Symbolic link refused/, 'refuses symlinked ancestor directory under PRIDE_LOG_DIR');
    }
    {
        my $victim = File::Spec->catfile($base, 'victim.txt');
        open my $vf, '>', $victim or die $!;
        print {$vf} "untouched";
        close $vf;
        my $link_log = File::Spec->catfile($real_dir, 'pride-launch-job_sym2.log');
        symlink($victim, $link_log) or die "symlink failed: $!";
        local $ENV{PRIDE_LOG_DIR} = $real_dir;
        eval { resolve_log_path('job_sym2', '1.2.3'); };
        like($@, qr/Symbolic link refused/, 'refuses symlinked launch log target');
        eval { open_log_no_follow($link_log); };
        like($@, qr/Symbolic link refused|Cannot open PRIDE log/, 'open_log_no_follow refuses symlink target');
    }
}

# 8. Keeps STDOUT/STDERR on fds 1 and 2 when invoked with closed standard handles.
{
    my $fd_dir_guard = tempdir(CLEANUP => 1);
    my $fd_dir = realpath($fd_dir_guard);

    my $child_script = File::Spec->catfile($fd_dir, 'child.pl');
    open my $ch, '>', $child_script or die "Cannot write $child_script: $!";
    print {$ch} <<'END_CHILD';
use strict;
use warnings;
print STDOUT "child-stdout-ok\n";
print STDERR "child-stderr-ok\n";
END_CHILD
    close $ch or die "Cannot close $child_script: $!";

    my $helper_script = File::Spec->catfile($fd_dir, 'closed_handles.pl');
    open my $hh, '>', $helper_script or die "Cannot write $helper_script: $!";
    print {$hh} <<'END_HELPER';
use strict;
use warnings;

my ($trampoline, $log_path, $child_path, $mode) = @ARGV;
require $trampoline;

close STDIN if $mode eq 'all';
close STDOUT;
close STDERR;

redirect_std_handles_to_log($log_path);

my $in_fd  = fileno(STDIN);
my $out_fd = fileno(STDOUT);
my $err_fd = fileno(STDERR);
print STDOUT "fds:in=$in_fd,out=$out_fd,err=$err_fd\n"
    or die "stdout print failed: $!\n";
print STDERR "parent-stderr-ok\n"
    or die "stderr print failed: $!\n";

my $rc = system { $^X } $^X, $child_path;
die "child failed with status $rc\n" if $rc != 0;
END_HELPER
    close $hh or die "Cannot close $helper_script: $!";

    for my $mode ('out-err', 'all') {
        my $fd_log = File::Spec->catfile($fd_dir, "closed-$mode.log");
        my $rc = system { $^X } $^X, $helper_script, $script, $fd_log, $child_script, $mode;
        is($rc, 0, "closed-handle redirect helper ($mode) exits 0");

        open my $lf, '<', $fd_log or die "Cannot read $fd_log: $!";
        local $/;
        my $content = <$lf>;
        close $lf;

        like($content, qr/^fds:in=0,out=1,err=2\r?$/m, "keeps STDIN/STDOUT/STDERR on fds 0/1/2 ($mode)");
        like($content, qr/^parent-stderr-ok\r?$/m, "routes parent STDERR to launch log ($mode)");
        like($content, qr/^child-stdout-ok\r?$/m, "routes child stdout to launch log ($mode)");
        like($content, qr/^child-stderr-ok\r?$/m, "routes child stderr to launch log ($mode)");
    }
}

# 9. Process-start closed fds (0/1/2 closed before exec) do not leak launcher script on stdin.
SKIP: {
    skip 'Unix process-start closed-fd test skipped on MSWin32', 5 if $^O eq 'MSWin32';
    my $start_dir_guard = tempdir(CLEANUP => 1);
    my $start_dir = realpath($start_dir_guard);
    my $start_log_dir = File::Spec->catdir($start_dir, 'logs');
    mkdir $start_log_dir or die "mkdir $start_log_dir failed: $!";

    my $copied_script = File::Spec->catfile($start_dir, 'pride-launch.pl');
    copy($script, $copied_script) or die "Cannot copy $script to $copied_script: $!";

    my $start_manifest = File::Spec->catfile($start_dir, 'app.toml');
    open my $smf, '>', $start_manifest or die "Cannot write $start_manifest: $!";
    print {$smf} "id = \"probe\"\n";
    close $smf or die "Cannot close $start_manifest: $!";

    my $start_runner = File::Spec->catfile($start_dir, 'pride-runner');
    open my $srf, '>', $start_runner or die "Cannot write $start_runner: $!";
    print {$srf} "#!$^X\n";
    print {$srf} <<'END_RUNNER';
use strict;
use warnings;
use File::Spec;
my $in_fd  = fileno(STDIN);
my $out_fd = fileno(STDOUT);
my $err_fd = fileno(STDERR);
my ($in_dev, $in_ino) = stat(STDIN);
my ($null_dev, $null_ino) = stat(File::Spec->devnull());
my $stdin_is_devnull = (defined $in_dev && defined $null_dev && $in_dev == $null_dev && $in_ino == $null_ino) ? 1 : 0;
print STDOUT "runner-fds=$in_fd,$out_fd,$err_fd\n";
print STDOUT "runner-stdin-devnull=$stdin_is_devnull\n";
print STDOUT "runner-stdout-ok\n";
print STDERR "runner-stderr-ok\n";
END_RUNNER
    close $srf or die "Cannot close $start_runner: $!";
    chmod 0755, $start_runner or die "chmod failed: $!";

    my $spawner_script = File::Spec->catfile($start_dir, 'spawn_closed.pl');
    open my $spf, '>', $spawner_script or die "Cannot write $spawner_script: $!";
    print {$spf} <<'END_SPAWNER';
use strict;
use warnings;
use POSIX ();

my ($trampoline, @args) = @ARGV;
POSIX::close(0);
POSIX::close(1);
POSIX::close(2);
exec { $^X } $^X, $trampoline, @args or POSIX::_exit(127);
END_SPAWNER
    close $spf or die "Cannot close $spawner_script: $!";

    local $ENV{PRIDE_LOG_DIR} = $start_log_dir;
    my $rc = system { $^X } $^X, $spawner_script, $copied_script, 'job_closed', '1.2.3';
    is($rc, 0, 'trampoline launched with pre-closed fds 0/1/2 exits 0');

    my $start_log = File::Spec->catfile($start_log_dir, 'pride-launch-job_closed.log');
    open my $slf, '<', $start_log or die "Cannot read $start_log: $!";
    local $/;
    my $start_content = <$slf>;
    close $slf;

    like($start_content, qr/^runner-fds=0,1,2$/m, 'runner inherits STDIN/STDOUT/STDERR on fds 0/1/2');
    like($start_content, qr/^runner-stdin-devnull=1$/m, 'runner stdin is devnull, not launcher script');
    like($start_content, qr/^runner-stdout-ok$/m, 'runner stdout reaches launch log after pre-closed startup');
    like($start_content, qr/^runner-stderr-ok$/m, 'runner stderr reaches launch log after pre-closed startup');
}

# 10. Legacy R12.2.0 ROID detection, single-arg launch, and per-launch legacy log path.
{
    my $roid = '1.3.46.670589.11.23033.5.0.22960.20260805095057901:1.3.46.670589.54.2.31538524814160961356.27538523734151655651';
    ok(is_legacy_roid_arg($roid), 'accepts Philips R12.2.0 colon-delimited ROID');
    ok(is_legacy_roid_arg('1.3.46.1'), 'accepts bare DICOM SeriesInstanceUID');
    ok(is_legacy_roid_arg('1.3.46.1:1.3.46.9,1.3.46.2:1.3.46.9'), 'accepts comma-separated legacy ROIDs');
    ok(!is_legacy_roid_arg('only-guid'), 'does not misclassify GUID as legacy ROID');
    ok(!is_legacy_roid_arg('../bad'), 'rejects path traversal as legacy ROID');
    ok(!is_legacy_roid_arg('1.2.03:1.2.4'), 'rejects leading-zero OID arc in legacy ROID');
    ok(!is_legacy_roid_arg('1.2.3:1.2.4:1.2.5'), 'rejects triple-colon legacy ROID');
    ok(!is_legacy_roid_arg('1.2.3 1.2.4'), 'rejects whitespace in legacy ROID');

    my $legacy_root_guard = tempdir(CLEANUP => 1);
    my $legacy_root = realpath($legacy_root_guard);
    local $ENV{PRIDE_LOG_DIR};
    local $ENV{PRIDE_INPUT_ROOT} = $legacy_root;
    my $legacy_log = resolve_log_path($roid);
    my $legacy_prefix = quotemeta(File::Spec->catfile($legacy_root, 'pride-launch-legacy-'));
    like(
        $legacy_log,
        qr/\A${legacy_prefix}\d{8}T\d{6}Z-\Q$$\E\.log\z/,
        'places per-launch legacy R12.2.0 log (timestamp + PID) under PRIDE_INPUT_ROOT'
    );

    SKIP: {
        skip 'Unix executable stub test skipped on MSWin32', 4 if $^O eq 'MSWin32';
        local $ENV{PRIDE_INPUT_ROOT};
        is(run_trampoline($bundle_dir, $roid), 0, 'accepts single-argument legacy R12.2.0 ROID invocation');
        open my $cf_leg, '<', $capture_path or die "Cannot read $capture_path: $!";
        my @got_leg = map { chomp; $_ } <$cf_leg>;
        close $cf_leg;
        is_deeply(
            \@got_leg,
            ['run', '--manifest', $manifest, '--', $roid],
            'forwards single legacy ROID verbatim after -- terminator'
        );

        is(
            run_trampoline($bundle_dir, $roid, ' '),
            0,
            'accepts legacy ROID with blank CommandArguments placeholder'
        );
        open my $cf_exp, '<', $capture_path or die "Cannot read $capture_path: $!";
        my @got_exp = map { chomp; $_ } <$cf_exp>;
        close $cf_exp;
        is_deeply(
            \@got_exp,
            ['run', '--manifest', $manifest, '--', $roid, ' '],
            'forwards legacy ROID and blank trailing placeholder verbatim without mangling PRIDE_EXPORTER'
        );
    }
}

done_testing();

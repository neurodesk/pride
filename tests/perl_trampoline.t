use strict;
use warnings;
use Cwd qw(realpath);
use File::Spec;
use File::Temp qw(tempdir);
use FindBin qw($Bin);
use Test::More;

my $script = File::Spec->catfile($Bin, '..', 'perl', 'pride-launch.pl');
require $script;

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

done_testing();

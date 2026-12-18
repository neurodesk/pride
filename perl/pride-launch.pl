use strict;
use warnings;
use Cwd qw(realpath);
use Fcntl qw(O_APPEND O_CREAT O_WRONLY);
use File::Basename qw(dirname);
use File::Path qw(make_path);
use File::Spec;
use FindBin qw($Bin);
use POSIX qw(strftime);

# Universal thin PRIDE trampoline stamped identically into every Neurodesk PRIDE bundle.
# Keeps Perl strictly to PRIDE process handoff and early loader-error logging; all job
# validation, DICOM I/O, processing, and publication live in pride-runner.exe.

my $DEFAULT_PRIDE_INPUT_ROOT = 'g:\pride\PrideInternalInputseries';

sub safe_guid_from_args {
    my (@args) = @_;
    if (@args >= 1 && defined $args[0] && $args[0] =~ /\A([A-Za-z0-9_-]{1,64})\z/) {
        return $1;
    }
    return undef;
}

sub is_valid_dicom_uid {
    my ($uid) = @_;
    return 0 unless defined $uid && length($uid) >= 3 && length($uid) <= 64;
    my @arcs = split /\./, $uid, -1;
    return 0 unless @arcs >= 2;
    for my $arc (@arcs) {
        return 0 unless $arc =~ /\A[0-9]+\z/;
        return 0 if length($arc) > 1 && substr($arc, 0, 1) eq '0';
    }
    return 1;
}

sub is_legacy_roid_arg {
    my ($raw) = @_;
    return 0 unless defined $raw && length($raw) && $raw !~ /\s/;
    my @items = split /,/, $raw, -1;
    return 0 unless @items >= 1;
    for my $item (@items) {
        my @parts = split /:/, $item, -1;
        return 0 unless @parts == 1 || @parts == 2;
        for my $part (@parts) {
            return 0 unless is_valid_dicom_uid($part);
        }
    }
    return 1;
}

sub utc_timestamp {
    return strftime('%Y-%m-%dT%H:%M:%SZ', gmtime());
}

sub resolve_pride_input_root {
    if (defined $ENV{PRIDE_INPUT_ROOT} && length $ENV{PRIDE_INPUT_ROOT}) {
        my $override = $ENV{PRIDE_INPUT_ROOT};
        die "Unsafe PRIDE_INPUT_ROOT containing control characters\n"
            if $override =~ /[\x00\r\n]/;
        return $override;
    }
    return $DEFAULT_PRIDE_INPUT_ROOT;
}

sub legacy_log_filename {
    my $compact_ts = strftime('%Y%m%dT%H%M%SZ', gmtime());
    return "pride-launch-legacy-$compact_ts-$$.log";
}

# Walk the target path and all existing ancestor directories to refuse symlinks.
# Note: on older Windows Perl (<5.34) or NTFS junctions, `-l` does not detect reparse points;
# kernel-enforced `OBJ_DONT_REPARSE` protection is enforced inside `pride-runner.exe`.
sub assert_no_symlink_path {
    my ($path, $label) = @_;
    return unless defined $path && length $path;
    my $cur = $path;
    my $prev = '';
    while (defined $cur && length $cur && $cur ne $prev) {
        die "Symbolic link refused for $label: $cur\n" if -l $cur;
        $prev = $cur;
        $cur = dirname($cur);
    }
    return;
}

sub open_log_no_follow {
    my ($log_path) = @_;
    assert_no_symlink_path($log_path, 'PRIDE launch log');
    my $flags = O_WRONLY | O_APPEND | O_CREAT;
    my $nofollow = eval { Fcntl::O_NOFOLLOW() };
    $flags |= $nofollow if defined $nofollow;
    sysopen(my $fh, $log_path, $flags, 0600)
        or die "Cannot open PRIDE log $log_path: $!\n";
    return $fh;
}

sub resolve_log_path {
    my (@args) = @_;
    my $guid = safe_guid_from_args(@args);

    # Keep logs out of the (potentially read-only) installation directory:
    # prefer PRIDE_LOG_DIR (tests/overrides), then the GUID workspace, then system temp.
    if (defined $ENV{PRIDE_LOG_DIR} && length $ENV{PRIDE_LOG_DIR}) {
        assert_no_symlink_path($ENV{PRIDE_LOG_DIR}, 'PRIDE_LOG_DIR');
        make_path($ENV{PRIDE_LOG_DIR});
        my $name = defined $guid ? "pride-launch-$guid.log" : 'pride-launch.log';
        my $candidate = File::Spec->catfile($ENV{PRIDE_LOG_DIR}, $name);
        assert_no_symlink_path($candidate, 'PRIDE launch log');
        return $candidate;
    }

    my $input_root = resolve_pride_input_root();
    if ($^O eq 'MSWin32' || (defined $ENV{PRIDE_INPUT_ROOT} && length $ENV{PRIDE_INPUT_ROOT})) {
        if (defined $guid) {
            assert_no_symlink_path($input_root, 'PRIDE input root');
            my $guid_dir = File::Spec->catdir($input_root, $guid);
            assert_no_symlink_path($guid_dir, 'GUID directory');
            eval { make_path($guid_dir); };
            if (!-l $guid_dir && -d $guid_dir && -w $guid_dir) {
                my $candidate = File::Spec->catfile($guid_dir, 'pride-launch.log');
                assert_no_symlink_path($candidate, 'PRIDE launch log');
                return $candidate;
            }
        } elsif (@args >= 1 && is_legacy_roid_arg($args[0])) {
            assert_no_symlink_path($input_root, 'PRIDE input root');
            eval { make_path($input_root); };
            if (!-l $input_root && -d $input_root && -w $input_root) {
                my $candidate = File::Spec->catfile($input_root, legacy_log_filename());
                assert_no_symlink_path($candidate, 'PRIDE launch log');
                return $candidate;
            }
        }
    }

    my $tmp = File::Spec->tmpdir();
    my $real_tmp = realpath($tmp);
    $tmp = $real_tmp if defined $real_tmp && length $real_tmp;
    my $name = defined $guid ? "pride-launch-$guid.log" : 'pride-launch.log';
    my $candidate = File::Spec->catfile($tmp, $name);
    assert_no_symlink_path($candidate, 'PRIDE launch log');
    return $candidate;
}

sub run_trampoline {
    my ($bin_dir, @args) = @_;
    my $runner   = File::Spec->catfile($bin_dir, $^O eq 'MSWin32' ? 'pride-runner.exe' : 'pride-runner');
    my $manifest = File::Spec->catfile($bin_dir, 'app.toml');
    if (!-f $manifest) {
        my $upstream_desc = File::Spec->catfile($bin_dir, 'upstream', 'scanner.json');
        my $root_desc     = File::Spec->catfile($bin_dir, 'scanner.json');
        if (-f $upstream_desc) {
            $manifest = $upstream_desc;
        } elsif (-f $root_desc) {
            $manifest = $root_desc;
        }
    }

    die "Usage: $0 <job-guid> <comma-separated-SeriesInstanceUIDs> [key=value ...]\n"
        . "       or (R12.2.0 legacy): $0 <SeriesInstanceUID[:StudyUID]> [key=value ...]\n"
        unless @args >= 2 || (@args == 1 && is_legacy_roid_arg($args[0]));
    die "Required runner not found: $runner\n"     unless -f $runner;
    die "Required manifest not found: $manifest\n" unless -f $manifest;

    # Use explicit indirect-object program form so Windows never falls back to a shell,
    # and terminate runner flags with '--' before PRIDE positional arguments.
    my @exec_args = ('run', '--manifest', $manifest);
    my $site_cfg  = File::Spec->catfile($bin_dir, 'site-config.json');
    if (-f $site_cfg) {
        push @exec_args, ('--site-config', $site_cfg);
    }
    if (defined $ENV{PRIDE_INPUT_ROOT} && length $ENV{PRIDE_INPUT_ROOT}) {
        push @exec_args, ('--input-root', resolve_pride_input_root());
    }
    push @exec_args, ('--', @args);
    my $ts = utc_timestamp();
    print "[$ts] Running: $runner @exec_args\n"
        or die "Cannot write to PRIDE launch log: $!\n";
    my $status = system { $runner } $runner, @exec_args;
    die "Could not start $runner: $!\n" if $status == -1;
    die "$runner terminated by signal " . ($status & 127) . "\n" if $status & 127;
    die "$runner exited with status " . ($status >> 8) . "\n" if $status;
    return 0;
}

sub redirect_std_handles_to_log {
    my ($log_path) = @_;
    my $devnull = File::Spec->devnull();
    # Always rebind STDIN (and pre-bind STDOUT) to devnull before opening the log:
    # if fd 0 was closed before Perl started, Perl can open this script itself on fd 0
    # while fileno(STDIN) still reports 0, which would otherwise leak into pride-runner.
    open STDIN,  '<', $devnull or die "Cannot reopen stdin: $!\n";
    open STDOUT, '>', $devnull or die "Cannot reopen stdout: $!\n";
    if (!defined fileno(STDERR) || fileno(STDERR) < 0) {
        open STDERR, '>', $devnull or die "Cannot reopen stderr: $!\n";
    }

    my $log = open_log_no_follow($log_path);
    open STDOUT, '>&', $log or die "Cannot redirect stdout: $!\n";
    open STDERR, '>&STDOUT' or die "Cannot redirect stderr: $!\n";
    if (defined fileno($log) && fileno($log) != fileno(STDOUT) && fileno($log) != fileno(STDERR)) {
        close $log or die "Cannot close temporary log handle: $!\n";
    }
    my $prev = select(STDOUT);
    $| = 1;
    select(STDERR);
    $| = 1;
    select($prev);
    return;
}

sub main {
    my $log_path = resolve_log_path(@ARGV);
    redirect_std_handles_to_log($log_path);
    run_trampoline($Bin, @ARGV);
    return;
}

main() unless caller;
1;

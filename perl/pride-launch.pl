use strict;
use warnings;
use File::Spec;
use FindBin qw($Bin);

# Universal thin PRIDE trampoline stamped identically into every Neurodesk PRIDE bundle.
# Keeps Perl strictly to PRIDE process handoff and early loader-error logging; all job
# validation, DICOM I/O, processing, and publication live in pride-runner.exe.

sub log_filename_for_args {
    my (@args) = @_;
    if (@args >= 1 && defined $args[0] && $args[0] =~ /\A([A-Za-z0-9_-]{1,64})\z/) {
        return "perl_out_$1.log";
    }
    return 'perl_out.log';
}

sub run_trampoline {
    my ($bin_dir, @args) = @_;
    my $runner   = File::Spec->catfile($bin_dir, $^O eq 'MSWin32' ? 'pride-runner.exe' : 'pride-runner');
    my $manifest = File::Spec->catfile($bin_dir, 'app.toml');

    die "Usage: $0 <job-guid> <comma-separated-SeriesInstanceUIDs> [key=value ...]\n"
        unless @args >= 2;
    die "Required runner not found: $runner\n"     unless -f $runner;
    die "Required manifest not found: $manifest\n" unless -f $manifest;

    # Use explicit indirect-object program form so Windows never falls back to a shell,
    # and terminate runner flags with '--' before PRIDE positional arguments.
    my @exec_args = ('run', '--manifest', $manifest, '--', @args);
    print "Running: $runner @exec_args\n";
    my $status = system { $runner } $runner, @exec_args;
    die "Could not start $runner: $!\n" if $status == -1;
    die "$runner terminated by signal " . ($status & 127) . "\n" if $status & 127;
    die "$runner exited with status " . ($status >> 8) . "\n" if $status;
    return 0;
}

sub main {
    my $log_path = File::Spec->catfile($Bin, log_filename_for_args(@ARGV));
    open my $log, '>>', $log_path
        or die "Cannot open PRIDE log $log_path: $!\n";
    open STDOUT, '>&', $log or die "Cannot redirect stdout: $!\n";
    open STDERR, '>&STDOUT' or die "Cannot redirect stderr: $!\n";
    $| = 1;
    run_trampoline($Bin, @ARGV);
    return;
}

main() unless caller;
1;

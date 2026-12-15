Rosemary for macOS
==================

bin/rosemary runs macOS applications: natively when the application has a
slice for this Mac's CPU, otherwise by recompiling its x86-64 slice.

Rosemary loads SDL3 at run time for windows, input and audio. Install it from
Homebrew before running anything with a user interface:

    brew install sdl3

The binaries are signed ad hoc, not with a Developer ID, so a copy downloaded
through a browser is quarantined. Clear the quarantine once after extracting:

    xattr -dr com.apple.quarantine Rosemary

Then run an application:

    Rosemary/bin/rosemary /path/to/Application.app

On Apple silicon, bin/rosemary-hv is the experimental Hypervisor.framework
companion. It is signed with the hypervisor entitlement; re-signing it without
that entitlement stops it from creating a VM.

See docs/usage.md in the source tree for runtime options.

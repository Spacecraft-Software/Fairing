# SPDX-FileCopyrightText: 2026 Mohamed Hammad <Mohamed.Hammad@SpacecraftSoftware.org>
# SPDX-License-Identifier: GPL-3.0-or-later
#
# NixOS VM test: an unencrypted Bravais-shaped machine boots through both
# splash instances to greetd. CI runs it under KVM.
#
# Verifies: FRN-SRS-014, FRN-SRS-015, FRN-SRS-017, FRN-SRS-032, FRN-SRS-035, FRN-SRS-036, FRN-SRS-070, FRN-SRS-107, FRN-SRS-110
#
# What it checks:
#   - the initrd instance drew on DRM and stopped at switch-root;
#   - the stage-2 instance carried the bar over, became ready, drew, and
#     stopped on the greetd handoff with exit 0, once logins were allowed and
#     before greetd started;
#   - the duration cache was written and /run/fairing is gone afterwards, so
#     the end-of-boot stop, which waited for greetd, was skipped;
#   - switch-to-configuration, as nixos-rebuild switch runs it, does not
#     start the splash again over the running session;
#   - the reboot shutdown splash, started as reboot.target starts it, draws
#     "Restarting" on DRM and holds until it is killed, and Escape starts the
#     overlay's journalctl inside its hardened unit, where it keeps running;
#   - with SPACECRAFT_A11Y=1 the power-off one writes "Powering off" as a
#     plain line on the console instead.
#
# `tcg = true` runs it without KVM, under QEMU's emulator: about ten times
# slower, so the units' 5 s start timeout is relaxed for the run.
{
  pkgs,
  module,
  tcg ? false,
}:
pkgs.testers.runNixOSTest {
  name = "fairing-boot";
  requiredFeatures.kvm = !tcg;

  nodes.machine =
    { config, lib, ... }:
    {
      imports = [ module ];
      steelbore.fairing = {
        enable = true;
        # QEMU's standard VGA; the splash starts on it in the initrd.
        kmsModules = [ "bochs" ];
      };
      boot.initrd.systemd.enable = true;
      # Test VMs ship without switch-to-configuration unless asked.
      system.switch.enable = true;
      systemd.services.fairing.serviceConfig.TimeoutStartSec = lib.mkIf tcg (lib.mkForce "120s");
      boot.initrd.systemd.services.fairing-initrd.serviceConfig.TimeoutStartSec = lib.mkIf tcg (
        lib.mkForce "120s"
      );
      systemd.services."fairing-shutdown@reboot".serviceConfig.TimeoutStartSec = lib.mkIf tcg (
        lib.mkForce "120s"
      );
      systemd.services."fairing-shutdown@poweroff".serviceConfig.TimeoutStartSec = lib.mkIf tcg (
        lib.mkForce "120s"
      );
      services.greetd = {
        enable = true;
        settings.default_session.command = "${lib.getExe' config.services.greetd.package "agreety"} --cmd true";
      };
    };

  testScript = ''
    import json

    def report(unit):
        """The splash's JSON report for this boot, from its journal."""
        lines = machine.succeed(
            f"journalctl -b -u {unit} -o cat --no-pager | grep '^{{\"data\"'"
        ).strip().splitlines()
        assert len(lines) == 1, f"{unit}: {lines}"
        return json.loads(lines[0])["data"]

    machine.wait_for_unit("greetd.service")

    initrd = report("fairing-initrd.service")
    assert initrd["reason"] == "switch-root", initrd
    assert initrd["backend"] == "drm", initrd
    # The report carries the f32 bar widened to f64: 0.30 reads 0.30000001.
    assert 0.0 < initrd["bar"] <= 0.30 + 1e-6, initrd

    system = report("fairing.service")
    assert system["reason"] == "handoff", system
    assert system["bar"] == 1.0, system
    assert abs(system["carried_bar"] - initrd["bar"]) < 1e-3, (initrd, system)
    assert system["dbus"], system
    assert system["first_frame_ms"] is not None, system
    assert system["release_ms"] is not None, system

    machine.succeed("test \"$(systemctl show fairing.service -p ExecMainStatus --value)\" = 0")
    machine.fail("systemctl is-failed --quiet fairing-initrd.service")
    machine.fail("systemctl is-failed --quiet fairing.service")
    machine.succeed("test \"$(systemctl show fairing-handoff.service -p Result --value)\" = success")

    def monotonic(unit, prop):
        return int(machine.succeed(f"systemctl show {unit} -p {prop} --value"))

    # Both instances reached "Started", which for Type=notify means READY=1
    # arrived; stage 2 sent it only after its first frame was on screen.
    initrd_log = machine.succeed("journalctl -b -u fairing-initrd.service -o cat --no-pager")
    assert "Started Fairing boot splash (initrd)." in initrd_log, initrd_log
    ready = monotonic("fairing.service", "ActiveEnterTimestampMonotonic")
    forked = monotonic("fairing.service", "ExecMainStartTimestampMonotonic")
    assert 0 < forked and ready - forked >= system["first_frame_ms"] * 1000, (forked, ready, system)
    # The splash held the screen until logins were allowed, and stopped
    # before greetd ran.
    allowed = monotonic("systemd-user-sessions.service", "ActiveEnterTimestampMonotonic")
    stopped = monotonic("fairing.service", "InactiveEnterTimestampMonotonic")
    started = monotonic("greetd.service", "ExecMainStartTimestampMonotonic")
    assert 0 < allowed <= stopped <= started, (allowed, stopped, started)

    machine.succeed("test -s /var/lib/fairing/boot-duration")
    machine.succeed("test ! -e /run/fairing")
    # The end-of-boot stop waited for greetd and found the splash gone.
    machine.wait_until_succeeds(
        "test \"$(systemctl show fairing-finished.service -p ConditionTimestampMonotonic --value)\" -gt 0"
    )
    machine.succeed("test \"$(systemctl show fairing-finished.service -p ConditionResult --value)\" = no")

    # What nixos-rebuild switch runs: it restarts every active target.
    machine.succeed("/run/current-system/bin/switch-to-configuration test")
    machine.succeed("test \"$(systemctl show fairing.service -p ActiveState --value)\" = inactive")
    machine.succeed("test \"$(systemctl show fairing.service -p ConditionResult --value)\" = no")

    # The reboot shutdown splash, as reboot.target starts it: Type=notify,
    # so the start returns once the first frame is drawn.
    machine.succeed("systemctl start fairing-shutdown@reboot.service")
    machine.succeed("systemctl is-active --quiet fairing-shutdown@reboot.service")
    # Escape opens the journal overlay; its journalctl must survive the
    # unit's sandbox, or the overlay could only say it cannot read.
    # The bracket keeps the pattern from matching the shell that runs pgrep.
    follow = "pgrep -f 'output=json [-]-follow'"
    machine.send_key("esc")
    machine.wait_until_succeeds(follow, timeout=30)
    machine.sleep(2)
    machine.succeed(follow)
    machine.succeed("systemctl stop fairing-shutdown@reboot.service")
    machine.fail(follow)
    shutdown = report("fairing-shutdown@reboot.service")
    assert shutdown["stage"] == "shutdown", shutdown
    assert shutdown["action"] == "reboot", shutdown
    assert shutdown["reason"] == "shutdown", shutdown
    assert shutdown["backend"] == "drm", shutdown
    assert shutdown["last_status"] == "Restarting", shutdown
    assert shutdown["frames"] >= 1, shutdown

    # Accessible mode, from the environment the manager hands its units:
    # plain lines on the console instead of frames.
    machine.succeed("systemctl set-environment SPACECRAFT_A11Y=1")
    machine.succeed("systemctl start fairing-shutdown@poweroff.service")
    # /dev/console is the last console= of the test VM, tty0, not the serial
    # port the driver reads: the line is read back from the VT itself.
    machine.wait_until_succeeds("grep -q 'Fairing Powering off' /dev/vcs", timeout=30)
    machine.succeed("systemctl stop fairing-shutdown@poweroff.service")
    machine.succeed("systemctl unset-environment SPACECRAFT_A11Y")
    lines = machine.succeed(
        "journalctl -b -u fairing-shutdown@poweroff.service -o cat --no-pager | grep '^{\"data\"'"
    ).strip().splitlines()
    accessible = json.loads(lines[-1])["data"]
    assert accessible["backend"] == "text", accessible
    assert accessible["action"] == "poweroff", accessible
    assert accessible["accessible"], accessible
  '';
}

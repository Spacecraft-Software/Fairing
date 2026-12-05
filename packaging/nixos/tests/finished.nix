# SPDX-FileCopyrightText: 2026 Mohamed Hammad <Mohamed.Hammad@SpacecraftSoftware.org>
# SPDX-License-Identifier: GPL-3.0-or-later
#
# NixOS VM test: a boot that ends without greetd, with the splash cut off
# from D-Bus, so it cannot see the boot finish. The module's
# `fairing-finished.service` stops it once multi-user.target is reached, and
# it leaves as `boot-finished`, exit 0 (FRN-SRS-111, T-051). `tcg = true`
# runs it without KVM.
#
# Verifies: FRN-SRS-111
{
  pkgs,
  module,
  tcg ? false,
}:
pkgs.testers.runNixOSTest {
  name = "fairing-finished";
  requiredFeatures.kvm = !tcg;

  nodes.machine =
    { config, lib, ... }:
    {
      imports = [ module ];
      steelbore.fairing = {
        enable = true;
        kmsModules = [ "bochs" ];
      };
      boot.initrd.systemd.enable = true;
      systemd.services.fairing.serviceConfig.TimeoutStartSec = lib.mkIf tcg (lib.mkForce "120s");
      # Under emulation the agent's ExecStopPost= outlasts the 1 s stop bound.
      systemd.services.fairing.serviceConfig.TimeoutStopSec = lib.mkIf tcg (lib.mkForce "30s");
      boot.initrd.systemd.services.fairing-initrd.serviceConfig.TimeoutStartSec = lib.mkIf tcg (
        lib.mkForce "120s"
      );
      services.greetd = {
        enable = true;
        settings.default_session.command = "${lib.getExe' config.services.greetd.package "agreety"} --cmd true";
      };
      # A boot to a target without greetd.
      systemd.services.greetd.enable = lib.mkForce false;
      # No bus for the splash, the one way it has to see the boot finish: an
      # empty /run/dbus in its namespace, made whether or not the bus has
      # created the directory yet.
      systemd.services.fairing.serviceConfig.TemporaryFileSystem = [ "/run/dbus:ro" ];
    };

  testScript = ''
    import json

    machine.wait_for_unit("multi-user.target")
    machine.wait_until_succeeds(
        "test \"$(systemctl show fairing.service -p ActiveState --value)\" = inactive"
    )
    line = machine.succeed(
        "journalctl -b -u fairing.service -o cat --no-pager | grep '^{\"data\"'"
    ).strip()
    data = json.loads(line)["data"]
    assert data["reason"] == "boot-finished", data
    assert not data["dbus"], data
    assert data["bar"] < 1.0, data
    machine.succeed("test \"$(systemctl show fairing.service -p ExecMainStatus --value)\" = 0")
    machine.succeed("test \"$(systemctl show fairing-finished.service -p ConditionResult --value)\" = yes")
    machine.succeed("test \"$(systemctl show fairing-finished.service -p Result --value)\" = success")
    # No handoff, so nothing was measured and no console was touched.
    machine.succeed("test ! -e /var/lib/fairing/boot-duration")
    machine.succeed("test ! -e /run/fairing")
  '';
}

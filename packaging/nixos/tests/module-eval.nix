# SPDX-FileCopyrightText: 2026 Mohamed Hammad <Mohamed.Hammad@SpacecraftSoftware.org>
# SPDX-License-Identifier: GPL-3.0-or-later
#
# Evaluates the steelbore.fairing module and checks the units it generates,
# without building or booting anything. A failed check fails evaluation and
# names itself. `nix flake check` runs it as `checks.<system>.module-eval`.
#
# Verifies: FRN-SRS-027, FRN-SRS-030, FRN-SRS-031, FRN-SRS-032, FRN-SRS-035, FRN-SRS-090, FRN-SRS-091, FRN-SRS-093, FRN-SRS-108, FRN-SRS-112
{
  pkgs,
  lib ? pkgs.lib,
}:
let
  base = {
    boot.loader.grub.enable = false;
    fileSystems."/" = {
      device = "/dev/vda";
      fsType = "ext4";
    };
    boot.initrd.systemd.enable = true;
    services.greetd = {
      enable = true;
      settings.default_session.command = "true";
    };
    system.stateVersion = "26.05";
    steelbore.fairing.enable = true;
  };

  evaluate =
    extra:
    import (pkgs.path + "/nixos/lib/eval-config.nix") {
      system = null;
      modules = [
        ../module.nix
        base
        extra
        { nixpkgs.hostPlatform = pkgs.stdenv.hostPlatform; }
      ];
    };

  config = (evaluate { }).config;
  failedAssertions =
    evaluated: map (a: a.message) (lib.filter (a: !a.assertion) evaluated.config.assertions);

  initrdUnits = config.boot.initrd.systemd.units;
  systemUnits = config.systemd.units;
  initrdText = initrdUnits."fairing-initrd.service".text;
  resetText = initrdUnits."fairing-console-reset.service".text;
  systemText = systemUnits."fairing.service".text;
  handoffText = systemUnits."fairing-handoff.service".text;
  finishedText = systemUnits."fairing-finished.service".text;
  # The final actions, one shutdown unit each (FRN-SRS-108).
  actions = [
    "poweroff"
    "reboot"
    "halt"
    "kexec"
    "soft-reboot"
  ];
  shutdownUnit = action: "fairing-shutdown@${action}.service";
  shutdownTexts = map (action: systemUnits.${shutdownUnit action}.text) actions;
  greetdText = systemUnits."greetd.service".text;
  consoleAgentText = systemUnits."systemd-ask-password-console.service".text;
  initrdConsoleAgentText = initrdUnits."systemd-ask-password-console.service".text;
  consoleWatchText = systemUnits."systemd-ask-password-console.path".text;
  initrdConsoleWatchText = initrdUnits."systemd-ask-password-console.path".text;

  # The same machine with the in-splash agent off.
  noAgent = (evaluate { steelbore.fairing.agent.enable = false; }).config;
  noAgentInitrdText = noAgent.boot.initrd.systemd.units."fairing-initrd.service".text;
  noAgentSystemText = noAgent.systemd.units."fairing.service".text;

  consoleAgent = "systemd-ask-password-console.service";
  # Does an ExecStopPost= line of `text` contain `needle`?
  stopPostHas =
    text: needle:
    lib.any (lib.hasInfix needle) (
      lib.filter (lib.hasPrefix "ExecStopPost=") (lib.splitString "\n" text)
    );
  agentFlagGone = text: stopPostHas text "rm -f /run/fairing/agent";
  consoleRearmed = text: stopPostHas text "restart systemd-ask-password-console.path";

  # Does `text` hold the line `line` exactly?
  hasLine = text: line: lib.elem line (lib.splitString "\n" text);

  # Every value of `key` in the unit `text`, split on spaces.
  directive =
    text: key:
    lib.concatMap (line: lib.splitString " " (lib.removePrefix "${key}=" line)) (
      lib.filter (lib.hasPrefix "${key}=") (lib.splitString "\n" text)
    );

  # FRN-SRS-031: no unit, in either stage, names a Fairing unit in a hard
  # dependency, and no Fairing unit is installed as a hard dependency.
  hardDependency = lib.any (
    line:
    lib.any (key: lib.hasPrefix key line) [
      "Requires="
      "Requisite="
      "BindsTo="
      "Upholds="
    ]
    && lib.hasInfix "fairing" line
  );
  unitHardDepends = unit: unit.text != null && hardDependency (lib.splitString "\n" unit.text);
  # Both stages, kept apart: many units exist under one name in each.
  allUnits = lib.attrValues initrdUnits ++ lib.attrValues systemUnits;
  fairingUnits = lib.filter (unit: lib.hasPrefix "fairing" unit.name) (
    lib.mapAttrsToList (name: unit: unit // { inherit name; }) initrdUnits
    ++ lib.mapAttrsToList (name: unit: unit // { inherit name; }) systemUnits
  );

  checks = {
    "FRN-SRS-030: fairing-initrd has DefaultDependencies=no" =
      hasLine initrdText "DefaultDependencies=no";
    "FRN-SRS-030: fairing-initrd is after systemd-udev-trigger.service" =
      lib.elem "systemd-udev-trigger.service" (directive initrdText "After");
    "FRN-SRS-030: fairing-initrd is wanted by initrd.target" =
      lib.elem "initrd.target" initrdUnits."fairing-initrd.service".wantedBy;
    "FRN-SRS-031: no unit hard-depends on a Fairing unit" =
      !(lib.any unitHardDepends allUnits);
    "FRN-SRS-031: no Fairing unit is installed as a hard dependency" = lib.all (
      unit: unit.requiredBy == [ ] && (unit.upheldBy or [ ]) == [ ]
    ) fairingUnits;
    "FRN-SRS-032: fairing.service is ordered before greetd.service" =
      lib.elem "greetd.service" (directive systemText "Before");
    "FRN-SRS-032: greetd's start stops fairing.service first" =
      lib.elem "greetd.service" systemUnits."fairing-handoff.service".wantedBy
      && lib.elem "greetd.service" (directive handoffText "Before")
      && lib.elem "fairing.service" (directive handoffText "After")
      && hasLine handoffText "Type=oneshot";
    "FRN-SRS-032: the handoff waits until logins are allowed, as greetd does" =
      lib.elem "systemd-user-sessions.service" (directive handoffText "After");
    "FRN-SRS-017: the handoff is marked before the splash is stopped" =
      let
        exec = lib.filter (lib.hasPrefix "ExecStart=") (lib.splitString "\n" handoffText);
        index = needle: lib.lists.findFirstIndex (lib.hasInfix needle) null exec;
      in
      index "touch /run/fairing/handoff" != null
      && index "touch /run/fairing/handoff" < index "systemctl stop fairing.service";
    "FRN-SRS-111: a boot that ends without greetd stops the splash" =
      lib.elem "multi-user.target" systemUnits."fairing-finished.service".wantedBy
      && lib.elem "multi-user.target" (directive finishedText "After")
      && hasLine finishedText "Type=oneshot"
      && hasLine finishedText "ConditionPathIsDirectory=/run/fairing";
    "FRN-SRS-111: it waits for greetd and the handoff, so a handoff is never cut short" =
      lib.elem "greetd.service" (directive finishedText "After")
      && lib.elem "fairing-handoff.service" (directive finishedText "After");
    "FRN-SRS-111: the boot's end is marked before the splash is stopped" =
      let
        exec = lib.filter (lib.hasPrefix "ExecStart=") (lib.splitString "\n" finishedText);
        index = needle: lib.lists.findFirstIndex (lib.hasInfix needle) null exec;
      in
      index "touch /run/fairing/finished" != null
      && index "touch /run/fairing/finished" < index "systemctl stop fairing.service";
    "the stop is not carried by greetd, which is Type=idle" =
      !(lib.hasInfix "fairing" greetdText);
    "FRN-SRS-032: fairing.service does not conflict with greetd.service" =
      !(lib.elem "greetd.service" (directive systemText "Conflicts"));
    "FRN-SRS-112: an initrd emergency or rescue shell starts after the console reset" =
      lib.all (
        unit:
        lib.elem unit initrdUnits."fairing-console-reset.service".wantedBy
        && lib.elem unit (directive resetText "Before")
      ) [ "emergency.service" "rescue.service" ]
      && lib.elem "fairing-initrd.service" (directive resetText "After")
      && hasLine resetText "Type=oneshot"
      && hasLine resetText "DefaultDependencies=no";
    "FRN-SRS-112: the console is reset only after a frame was left on it" =
      hasLine resetText "ConditionPathExists=/run/fairing/held";
    "FRN-SRS-112: the reset restores the palette, shows the cursor and clears" =
      hasLine resetText "TTYPath=/dev/tty0"
      && hasLine resetText "StandardOutput=tty"
      && lib.any (lib.hasInfix ''printf "\x1b]R\x1b[0m\x1b[?25h\x1b[H\x1b[2J"'') (
        lib.splitString "\n" resetText
      );
    "FRN-SRS-112: the initrd carries printf for the reset" = lib.any (
      path: lib.hasSuffix "/bin/printf" (toString (path.source or path))
    ) config.boot.initrd.systemd.storePaths;
    "FRN-SRS-034: emergency mode stops the initrd splash" =
      lib.elem "emergency.target" (directive initrdText "Conflicts");
    "FRN-SRS-034: rescue and emergency mode stop the stage-2 splash" = lib.all (
      target: lib.elem target (directive systemText "Conflicts")
    ) [ "emergency.target" "rescue.target" ];
    "FRN-SRS-027: the console agent asks only while the splash agent is down" =
      hasLine consoleAgentText "ConditionPathExists=!/run/fairing/agent"
      && hasLine initrdConsoleAgentText "ConditionPathExists=!/run/fairing/agent";
    "FRN-SRS-027: the console agent's watch is held back the same way" =
      hasLine consoleWatchText "ConditionPathExists=!/run/fairing/agent"
      && hasLine initrdConsoleWatchText "ConditionPathExists=!/run/fairing/agent";
    "the console agent's watch is checked again once the splash agent is up" =
      lib.all (
        text:
        lib.any (lib.hasInfix "try-restart systemd-ask-password-console.path") (
          lib.filter (lib.hasPrefix "ExecStartPost=") (lib.splitString "\n" text)
        )
      ) [ initrdText systemText ];
    "FRN-SRS-027: every way out of either splash lowers the agent flag" =
      agentFlagGone initrdText && agentFlagGone systemText;
    "FRN-SRS-027: every way out of either splash re-arms the console agent" =
      consoleRearmed initrdText && consoleRearmed systemText;
    "with the agent on, a question does not stop the splash" =
      !(lib.elem consoleAgent (directive initrdText "Conflicts"))
      && !(lib.elem consoleAgent (directive systemText "Conflicts"));
    "the initrd agent is up before LUKS asks" =
      lib.elem "cryptsetup-pre.target" (directive initrdText "Before")
      && lib.elem "cryptsetup-pre.target" (directive initrdText "Wants");
    "the initrd console agent waits for the splash agent" =
      lib.elem "fairing-initrd.service" (directive initrdConsoleAgentText "After")
      && lib.elem "fairing-initrd.service" (directive initrdConsoleWatchText "After");
    "the stage-2 console agent is not ordered after the splash" =
      !(lib.elem "fairing.service" (directive consoleWatchText "After"));
    "on a non-US keymap the agent is off by default" =
      !(evaluate { console.keyMap = "de"; }).config.steelbore.fairing.agent.enable;
    "a non-US keymap with the agent forced on warns" = lib.any (lib.hasInfix "fixed US layout") (
      (evaluate {
        console.keyMap = "de";
        steelbore.fairing.agent.enable = true;
      }).config.warnings
    );
    "with the agent off, the splash runs with --no-agent" =
      lib.hasInfix "--no-agent" noAgentInitrdText && lib.hasInfix "--no-agent" noAgentSystemText;
    "with the agent off, a question stops either splash for the console agent" =
      lib.elem consoleAgent (directive noAgentInitrdText "Conflicts")
      && lib.elem consoleAgent (directive noAgentSystemText "Conflicts");
    "with the agent off, the console agent is not held back" =
      !(lib.hasInfix "/run/fairing/agent" (
        noAgent.systemd.units."systemd-ask-password-console.service".text or ""
      ));
    "FRN-SRS-106: stage 2 readies greetd's console at the handoff, the initrd does not" =
      lib.hasInfix "--handoff-console /dev/tty1" systemText
      && !(lib.hasInfix "--handoff-console" initrdText);
    "fairing.service starts only during a boot" =
      hasLine systemText "ConditionPathIsDirectory=/run/fairing";
    "the initrd keeps /run/fairing across switch-root" =
      hasLine initrdText "RuntimeDirectoryPreserve=yes";
    "FRN-SRS-090: the theme artefact is in the initrd" = lib.any (
      path: lib.hasSuffix "/theme.fairing" (toString (path.source or path))
    ) config.boot.initrd.systemd.storePaths;
    "FRN-SRS-090: simpledrm is loaded in the initrd" =
      lib.elem "simpledrm" config.boot.initrd.kernelModules;
    "FRN-SRS-090: the configured KMS drivers are loaded in the initrd" =
      lib.elem "i915" (evaluate { steelbore.fairing.kmsModules = [ "i915" ]; }).config.boot.initrd.kernelModules;
    "FRN-SRS-090: the module installs all four units" =
      initrdUnits ? "fairing-initrd.service"
      && lib.all (unit: systemUnits ? ${unit}) [
        "fairing.service"
        "fairing-handoff.service"
      ]
      && lib.all (action: systemUnits ? ${shutdownUnit action}) actions
      && !(systemUnits ? "fairing-shutdown.service");
    "the agent's keyboards are readable in the initrd: evdev is loaded" =
      lib.elem "evdev" config.boot.initrd.kernelModules;
    "the overlay's keyboards are readable with the agent off too" =
      lib.elem "evdev" noAgent.boot.initrd.kernelModules;
    "FRN-SRS-060: the overlay's journalctl is in the initrd" = lib.any (
      path: lib.hasSuffix "/bin/journalctl" (toString (path.source or path))
    ) config.boot.initrd.systemd.storePaths;
    "FRN-SRS-060: every splash is told which journalctl to run" = lib.all (
      text: lib.hasInfix "--journalctl /nix/store/" text
    ) ([ initrdText systemText ] ++ shutdownTexts);
    "FRN-SRS-108: each final target pulls in its own shutdown splash alone" = lib.all (
      action: systemUnits.${shutdownUnit action}.wantedBy == [ "${action}.target" ]
    ) actions;
    "FRN-SRS-108: each shutdown splash names its action on the command line" = lib.all (
      action:
      lib.hasInfix "--stage shutdown " systemUnits.${shutdownUnit action}.text
      && lib.hasInfix " --action ${action}\n" systemUnits.${shutdownUnit action}.text
    ) actions;
    "FRN-SRS-035: no shutdown splash has default dependencies" = lib.all (
      text: hasLine text "DefaultDependencies=no"
    ) shutdownTexts;
    "FRN-SRS-035: nothing stops a shutdown splash before the final kill" = lib.all (
      text:
      !(lib.elem "shutdown.target" (directive text "Conflicts"))
      && !(lib.elem "shutdown.target" (directive text "Before"))
    ) shutdownTexts;
    "FRN-SRS-035: each shutdown splash waits for the screen to be free" = lib.all (
      text:
      lib.all (unit: lib.elem unit (directive text "After")) [
        "greetd.service"
        "fairing.service"
        "user.slice"
      ]
    ) shutdownTexts;
    "FRN-SRS-035: the machine goes down only once the shutdown splash is drawn" = lib.all (
      action:
      lib.elem "systemd-${action}.service" (directive systemUnits.${shutdownUnit action}.text "Before")
      && hasLine systemUnits.${shutdownUnit action}.text "Type=notify"
    ) actions;
    "FRN-SRS-090: quiet and splash are on the kernel command line" =
      lib.all (p: lib.elem p config.boot.kernelParams) [
        "quiet"
        "splash"
      ];
    "FRN-SRS-093: fairing.service bounds its capabilities" =
      hasLine systemText "CapabilityBoundingSet=CAP_SYS_ADMIN CAP_SYS_TTY_CONFIG";
    "FRN-SRS-093: fairing.service has ProtectSystem=strict" =
      hasLine systemText "ProtectSystem=strict";
    "FRN-SRS-093: fairing.service has ProtectHome=yes" = hasLine systemText "ProtectHome=yes";
    "FRN-SRS-093: fairing.service has PrivateTmp=disconnected" =
      hasLine systemText "PrivateTmp=disconnected";
    "FRN-SRS-093: fairing.service writes only its two directories" =
      hasLine systemText "ReadWritePaths=/var/lib/fairing /run/fairing";
    "the module's own configuration raises no assertion" = failedAssertions (evaluate { }) == [ ];
    "FRN-SRS-091: Plymouth alongside Fairing is a configuration error" = lib.any (
      message: lib.hasInfix "replaces Plymouth" message
    ) (failedAssertions (evaluate { boot.plymouth.enable = true; }));
    "an unregistered palette is a configuration error" = lib.any (
      message: lib.hasInfix "not a registered palette" message
    ) (failedAssertions (evaluate { steelbore.fairing.palette = "tokyo-night"; }));
    "a registered palette is accepted" =
      failedAssertions (evaluate { steelbore.fairing.palette = "steelbore-high-contrast"; }) == [ ];
    "a disabled module adds no unit" =
      !((evaluate { steelbore.fairing.enable = lib.mkForce false; }).config.systemd.units ? "fairing.service");
  };

  failures = lib.attrNames (lib.filterAttrs (_: passed: !passed) checks);
in
if failures == [ ] then
  pkgs.runCommand "fairing-module-eval" { } ''
    printf '%s\n' ${lib.escapeShellArgs (lib.attrNames checks)} > "$out"
  ''
else
  throw "steelbore.fairing module checks failed:\n  ${lib.concatStringsSep "\n  " failures}"

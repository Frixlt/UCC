# SPDX-License-Identifier: GPL-3.0-or-later
{
  config,
  lib,
  pkgs,
  utils,
  ...
}:

let
  cfg = config.services.uccd;
  extraArgsString = utils.escapeSystemdExecArgs cfg.extraArgs;
  videoDrivers = config.services.xserver.videoDrivers or [ ];
  nvidiaPackage = lib.attrByPath [ "hardware" "nvidia" "package" ] null config;
  hasNvidia = lib.elem "nvidia" videoDrivers && nvidiaPackage != null;
  nvidiaBinPath = lib.optionalString hasNvidia ":${lib.makeBinPath [ nvidiaPackage ]}";
  # libnvidia-ml.so.1 is loaded via dlopen() at runtime; NixOS exposes it under
  # /run/opengl-driver/lib which is always set up when nvidia drivers are enabled.
  nvidiaLibPath = lib.optionalString hasNvidia "/run/opengl-driver/lib";
in
{
  options.services.uccd = {
    enable = lib.mkEnableOption "Uniwill Control Center daemon (uccd)";

    package = lib.mkOption {
      type = lib.types.package;
      default = pkgs.ucc or (pkgs.callPackage ../package.nix { src = ../.; });
      defaultText = "pkgs.ucc (or callPackage ../package.nix)";
      description = "The `ucc` package providing `uccd`.";
    };

    extraArgs = lib.mkOption {
      type = lib.types.listOf lib.types.str;
      default = [ ];
      example = [ "--debug" ];
      description = "Extra arguments passed to `uccd --start`.";
    };

    enableSleepHandler = lib.mkOption {
      type = lib.types.bool;
      default = true;
      description = "Preserve and restore UCC state on suspend and hibernate.";
    };
  };

  config = lib.mkIf cfg.enable {
    # Add the package to the system profile so desktop clients and CLI tools are on PATH.
    environment.systemPackages = [ cfg.package ];

    # Install the Polkit policy so that unprivileged GUI users can
    # authenticate for privileged D-Bus operations.
    security.polkit.enable = true;

    # Make the D-Bus service config and Polkit policy discoverable at the
    # system level.  environment.systemPackages alone is not sufficient for
    # system-bus configs and Polkit action definitions.
    services.dbus.packages = [ cfg.package ];
    environment.pathsToLink = [
      "/share/polkit-1"
      "/share/ucc"
    ];

    environment.etc = {
      "xdg/autostart/ucc-desktop-tray.desktop".source =
        "${cfg.package}/etc/xdg/autostart/ucc-desktop-tray.desktop";
      "xdg/autostart/ucc-session-agent.desktop".source =
        "${cfg.package}/etc/xdg/autostart/ucc-session-agent.desktop";
    };

    systemd.packages = [
      (pkgs.linkFarm "ucc-user-units" [
        {
          name = "lib/systemd/user/ucc-desktop-tray.service";
          path = "${cfg.package}/lib/systemd/user/ucc-desktop-tray.service";
        }
        {
          name = "lib/systemd/user/ucc-session-agent.service";
          path = "${cfg.package}/lib/systemd/user/ucc-session-agent.service";
        }
      ])
    ];

    systemd.tmpfiles.rules = [
      "d /etc/ucc 0755 root root - -"
    ];

    systemd.services.uccd = {
      description = "Uniwill Control Center Daemon";
      documentation = [ "man:uccd(8)" ];
      wants = [ "systemd-modules-load.service" ];
      after = [
        "dbus.service"
        "bluetooth.service"
        "systemd-modules-load.service"
        "systemd-udev-trigger.service"
        "nvidia-persistenced.service"
        "nvidia-powerd.service"
        "systemd-suspend.service"
        "systemd-hibernate.service"
        "systemd-hybrid-sleep.service"
        "systemd-suspend-then-hibernate.service"
      ];
      requires = [ "dbus.service" ];
      conflicts = [
        "tccd.service"
        "tuxedo-power.service"
      ];
      before = [
        "tccd.service"
        "tuxedo-power.service"
      ];
      wantedBy = [ "multi-user.target" ];

      unitConfig = {
        StartLimitIntervalSec = "60s";
        StartLimitBurst = 5;
      };

      serviceConfig = {
        Type = "dbus";
        BusName = "com.uniwill.uccd";
        ExecStart =
          "${cfg.package}/bin/uccd --start" + lib.optionalString (cfg.extraArgs != [ ]) " ${extraArgsString}";
        ExecStopPost = "-${cfg.package}/lib/ucc/ucc-hardware --fan-auto";
        Environment = [
          "PATH=/run/wrappers/bin:/run/current-system/sw/bin${nvidiaBinPath}"
        ]
        ++ lib.optionals hasNvidia [
          "LD_LIBRARY_PATH=${nvidiaLibPath}"
        ];
        Restart = "on-failure";
        RestartSec = "5s";
        TimeoutStopSec = "10s";
        RuntimeDirectory = "ucc";
        RuntimeDirectoryMode = "0700";
        RuntimeDirectoryPreserve = "yes";
        ConfigurationDirectory = "ucc";
        ConfigurationDirectoryMode = "0755";
        StateDirectory = "ucc";
        StateDirectoryMode = "0700";
        User = "root";
        UMask = "0077";
        StandardOutput = "journal";
        StandardError = "journal";
        SyslogIdentifier = "uccd";

        PrivateTmp = true;
        ProtectSystem = "strict";
        ProtectHome = true;
        NoNewPrivileges = true;
        ReadWritePaths = [
          "/etc/ucc"
          "/run/ucc"
          "/var/lib/ucc"
          "/sys/devices"
          "-/proc/sys/kernel/nmi_watchdog"
          "-/proc/sys/vm/dirty_writeback_centisecs"
          "-/proc/acpi/wakeup"
          "-/sys/module/snd_hda_intel/parameters/power_save"
          "-/sys/module/pcie_aspm/parameters/policy"
          "-/sys/firmware/acpi/platform_profile"
          "-/sys/firmware/efi/efivars/OemMagicVariable-9f33f85c-13ca-4fd1-9c4a-96217722c593"
        ];
        # Hardware controls use writable device sysfs (CPU, LEDs and charging) via explicit ReadWritePaths.
        ProtectKernelTunables = true;
        ProtectKernelModules = true;
        ReadOnlyPaths = [
          "-/proc/sys"
          "-/proc/sysrq-trigger"
          "-/sys/firmware"
          "-/sys/module"
          "-/sys/kernel"
          "-/sys/power"
          "-/sys/fs"
          "-/proc/acpi"
          "-/proc/irq"
          "-/sys/bus"
          "-/sys/class"
          "-/sys/block"
          "-/proc/bus"
          "-/proc/fs"
          "-/usr/lib/modules"
        ];
        ProtectKernelLogs = true;
        ProtectControlGroups = true;
        ProtectClock = true;
        ProtectHostname = true;
        PrivateIPC = true;
        KeyringMode = "private";
        TasksMax = 128;
        MemoryMax = "512M";
        DevicePolicy = "closed";
        DeviceAllow = [
          "char-misc rw"
          "char-hidraw rw"
          "char-drm r"
          "char-nvidia rw"
          "char-nvidia-frontend rw"
          "char-nvidia-caps rw"
        ];
        RestrictNamespaces = true;
        RestrictSUIDSGID = true;
        RestrictRealtime = true;
        SystemCallArchitectures = "native";
        SystemCallFilter = [
          "@system-service"
          "~@mount @reboot @swap @clock @module @debug @obsolete @cpu-emulation"
        ];
        SystemCallErrorNumber = "EPERM";
        LockPersonality = true;
        MemoryDenyWriteExecute = true;
        CapabilityBoundingSet = [
          "CAP_NET_ADMIN"
          "CAP_SYS_ADMIN"
          "CAP_LINUX_IMMUTABLE"
        ];
        RestrictAddressFamilies = [
          "AF_UNIX"
          "AF_NETLINK"
        ];
      };
    };

    systemd.services.uccd-sleep = lib.mkIf cfg.enableSleepHandler {
      description = "Preserve UCCD runtime settings across system sleep";
      documentation = [ "man:uccd(8)" ];
      after = [ "dbus.service" ];
      before = [
        "sleep.target"
        "nvidia-suspend.service"
        "nvidia-hibernate.service"
      ];
      requiredBy = [ "sleep.target" ];

      unitConfig = {
        DefaultDependencies = false;
        StopWhenUnneeded = true;
      };
      serviceConfig = {
        Type = "oneshot";
        RemainAfterExit = true;
        ExecStart = "${cfg.package}/lib/ucc/ucc-sleep prepare";
        ExecStopPost = "${cfg.package}/lib/ucc/ucc-sleep resume";
        TimeoutStartSec = "60s";
        TimeoutStopSec = "30s";
        RuntimeDirectory = "ucc";
        RuntimeDirectoryMode = "0700";
        RuntimeDirectoryPreserve = "yes";
        User = "root";
        UMask = "0077";
        ProtectSystem = "strict";
        ProtectHome = true;
        PrivateTmp = true;
        NoNewPrivileges = true;
        ProtectKernelTunables = true;
        ProtectKernelModules = true;
        ProtectKernelLogs = true;
        ProtectControlGroups = true;
        ProtectClock = true;
        ProtectHostname = true;
        PrivateIPC = true;
        KeyringMode = "private";
        TasksMax = 64;
        MemoryMax = "128M";
        DevicePolicy = "closed";
        DeviceAllow = [ "char-misc rw" ];
        RestrictNamespaces = true;
        RestrictSUIDSGID = true;
        RestrictRealtime = true;
        SystemCallArchitectures = "native";
        SystemCallFilter = [
          "@system-service"
          "~@mount @reboot @swap @clock @module @debug @obsolete @cpu-emulation"
        ];
        SystemCallErrorNumber = "EPERM";
        LockPersonality = true;
        MemoryDenyWriteExecute = true;
        ReadOnlyPaths = [
          "-/proc/sys"
          "-/proc/sysrq-trigger"
          "-/sys/firmware"
          "-/sys/module"
          "-/sys/kernel"
          "-/sys/power"
          "-/sys/fs"
          "-/proc/acpi"
          "-/proc/irq"
          "-/sys/bus"
          "-/sys/class"
          "-/sys/block"
          "-/proc/bus"
          "-/proc/fs"
        ];
        ReadWritePaths = [
          "/run/ucc"
          "/sys/devices"
          "-/proc/acpi/wakeup"
        ];
        CapabilityBoundingSet = [ "CAP_SYS_ADMIN" ];
        RestrictAddressFamilies = [ "AF_UNIX" ];
      };
    };
  };
}

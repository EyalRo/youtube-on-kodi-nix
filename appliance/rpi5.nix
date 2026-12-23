# The appliance on a Raspberry Pi 5, booting from a micro-SD card: the `rpi5` host in ../flake.nix.
#   nix build .#nixosConfigurations.rpi5.config.system.build.sdImage   (on an aarch64 machine)
# .github/workflows/rpi5-image.yml builds it on GitHub's ARM runners.
#
# test-rpi5-boot.sh boots the image in QEMU and plays a film. **Untested on the hardware**: the HDMI,
# audio and decoder values below come from the Pi and mpv sources, not from a running Pi 5.
{ config, lib, pkgs, nixos-raspberrypi, ... }:

let
  nas = "/mnt/nas-k8s";
  nasHost = "192.168.0.100";
  library = "${nas}/media-media-library-pvc-be51baa2-d7e2-4676-9de6-9961383f11bb";
  shares = [ "movies" "tv" "roms" "youtube" ];
in
{
  imports = [
    nixos-raspberrypi.nixosModules.raspberry-pi-5.base
    nixos-raspberrypi.nixosModules.raspberry-pi-5.display-vc4
    nixos-raspberrypi.nixosModules.raspberry-pi-5.bluetooth
    nixos-raspberrypi.nixosModules.sd-image
    ./module.nix
    ./kiosk.nix
  ];

  networking.hostName = "shmetflix-pi";
  system.stateVersion = "26.05";
  time.timeZone = "America/Los_Angeles";
  documentation.enable = false;
  # snes9x and genesis-plus-gx in the kiosk's RetroArch are `unfreeRedistributable`.
  nixpkgs.config.allowUnfree = true;
  # The SD image profile turns ZFS on, which means building its module for the Pi kernel.
  boot.supportedFilesystems.zfs = lib.mkForce false;
  boot.supportedFilesystems.nfs4 = true;

  # Only Raspberry Pi's FFmpeg fork drives the Pi 5's HEVC decoder. mpv and the player (libmpv) are
  # built against it; everything else keeps the stock, cached FFmpeg.
  nixpkgs.overlays = [
    (final: prev: {
      mpv-unwrapped = prev.mpv-unwrapped.override {
        ffmpeg = nixos-raspberrypi.packages.aarch64-linux.ffmpeg_8;
      };
    })
  ];

  # ---- network and remote access: wired DHCP, ssh with keys only, mDNS name ------------------------
  networking.networkmanager.enable = true;
  services.avahi = {
    enable = true;
    nssmdns4 = true;
    publish = { enable = true; addresses = true; };
  };
  services.openssh = {
    enable = true;
    settings.PasswordAuthentication = false;
    settings.KbdInteractiveAuthentication = false;
  };
  users.users.stags = {
    isNormalUser = true;
    extraGroups = [ "wheel" "networkmanager" "video" "audio" ];
    openssh.authorizedKeys.keys = [
      "ssh-ed25519 AAAAC3NzaC1lZDI1NTE5AAAAILQ3ueSjCunmENDU8CMOKwoT+igDTQcG9R9sgzMPCquo"
      "ssh-ed25519 AAAAC3NzaC1lZDI1NTE5AAAAILQMFfX9yWcbng9ae6ydbH49FHpg39P7ZE+yM9IayblV"
    ];
  };
  # No account has a password, so sudo cannot ask for one.
  security.sudo.wheelNeedsPassword = false;
  nix.settings.experimental-features = [ "nix-command" "flakes" ];
  nix.settings.trusted-users = [ "@wheel" ];

  # The LAN router answers with ICMP redirects that break NFS from another subnet; always go through
  # the gateway.
  boot.kernel.sysctl = {
    "net.ipv4.conf.all.accept_redirects" = 0;
    "net.ipv4.conf.default.accept_redirects" = 0;
    "net.ipv4.conf.all.secure_redirects" = 0;
    "net.ipv4.conf.default.secure_redirects" = 0;
  };

  # ---- the library: the NAS export, bound read-only under /media ----------------------------------
  fileSystems = {
    ${nas} = {
      device = "${nasHost}:/volume1/k8s";
      fsType = "nfs4";
      options = [
        "ro"
        "_netdev"
        "noauto"
        "nofail"
        "x-systemd.automount"
        "x-systemd.requires=network-online.target"
        "x-systemd.device-timeout=10s"
        "x-systemd.mount-timeout=10s"
        "soft"
        "noatime"
      ];
    };
  } // lib.listToAttrs (map
    (share: lib.nameValuePair "/media/${share}" {
      device = "${library}/${share}";
      fsType = "none";
      options = [ "bind" "ro" "nofail" "x-systemd.requires-mounts-for=${nas}" ];
    })
    shares);

  # Start mediad only once the library is mounted, not on an empty /media.
  systemd.services.mediad.unitConfig.RequiresMountsFor = map (share: "/media/${share}") shares;

  # Nothing else retries a mount that failed at boot (NAS or network down): try again every minute,
  # then start mediad if it is not running.
  systemd.services.media-retry = {
    description = "Retry the NAS mount and /media binds, then start mediad";
    serviceConfig.Type = "oneshot";
    path = with pkgs; [ systemd util-linux nfs-utils ];
    script = ''
      set -uo pipefail
      systemctl reset-failed mnt-nas\\x2dk8s.automount mnt-nas\\x2dk8s.mount 2>/dev/null || true
      for m in ${nas} ${lib.concatMapStringsSep " " (share: "/media/${share}") shares}; do
        if ! mountpoint -q "$m" && ! mount "$m"; then
          echo "warning: cannot mount $m (NAS ${nasHost} unreachable?)" >&2
          exit 0
        fi
      done
      systemctl is-active --quiet mediad.service || systemctl start mediad.service
    '';
  };
  systemd.timers.media-retry = {
    wantedBy = [ "timers.target" ];
    timerConfig = {
      OnBootSec = "1min";
      OnUnitActiveSec = "1min";
    };
  };

  # ---- the appliance ------------------------------------------------------------------------------
  hardware.graphics.enable = true;
  hardware.bluetooth.powerOnBoot = true;

  # Without -d the UI makes room for a window title bar, which leaves a black strip at the bottom.
  services.cage.extraArguments = [ "-d" ];

  services.media-appliance = {
    enable = true;
    package = pkgs.callPackage ./package.nix { debug = true; };
    artsync.enable = true;
    kiosk = {
      enable = true;
      package = pkgs.callPackage ./ui/package.nix { debug = true; };
      # kiosk.nix's splash sets boot.initrd.verbose, which newer NixOS releases remove. Without it the boot
      # messages also stay visible, which a first boot on new hardware needs.
      bootSplash = false;
      display = "cage";
      # The HDMI port next to the USB-C power socket.
      drmConnector = "HDMI-A-1";
      audioDevice = "alsa/hdmi:CARD=vc4hdmi0,DEV=0";
      # 1080p to start with: mpv on a Pi 5 is reported to drop frames when it draws to a 4K output
      # (https://github.com/mpv-player/mpv/issues/17447).
      outputMode = "1920x1080@60";
      scaleFactor = "1";
      # HEVC on the Pi's decoder (`drm`), everything else on the CPU, with mpv's cheap scalers.
      mpvExtraArgs = "--hwdec=drm --profile=fast";
      victorialogs = "192.168.0.39:9428";
    };
  };
}

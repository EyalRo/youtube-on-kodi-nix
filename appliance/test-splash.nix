# VM test: the boot splash on a 4K display. The Shmetflix logo pulses between full and 60%
# opacity, and Plymouth still lets go of the display when the kiosk asks for it.
{ pkgs, ui, modules }:

pkgs.testers.runNixOSTest {
  name = "media-appliance-splash";

  nodes.machine = { pkgs, lib, ... }: {
    imports = modules;
    boot.initrd.systemd.enable = true; # as on the NUC
    boot.initrd.kernelModules = [ "virtio_gpu" ];
    boot.consoleLogLevel = lib.mkForce 0; # the test driver sets another
    # The test driver's serial console would make Plymouth fall back to text.
    boot.kernelParams = [ "plymouth.ignore-serial-consoles" ];
    virtualisation.memorySize = 2048;
    virtualisation.cores = 2;
    virtualisation.qemu.options = [ "-vga none" "-device virtio-gpu-pci,xres=3840,yres=2160" ];
    services.media-appliance = {
      package = pkgs.emptyDirectory; # only the display side is under test
      kiosk = { enable = true; package = ui; display = "cage"; retroarch = pkgs.emptyDirectory; };
    };
    # Keep the splash up until the test takes it down the way the kiosk does.
    systemd.services."cage-tty1".enable = lib.mkForce false;
    systemd.services.plymouth-quit.enable = false;
    systemd.services.plymouth-quit-wait.enable = false;
  };

  testScript = ''
    import subprocess
    import time

    WIDTH, HEIGHT = 3840, 2160
    BACKGROUND = (0x0e, 0x13, 0x17)  # the UI's #0e1318, as Plymouth rounds it

    def frame(name):
        """Dump the screen; return its pixels."""
        path = machine.out_dir / f"{name}.ppm"
        path.unlink(missing_ok=True)
        machine.send_monitor_command(f"screendump {path}")
        data = path.read_bytes()
        header = f"P6\n{WIDTH} {HEIGHT}\n255\n".encode()
        assert data.startswith(header), data[:20]
        return data[len(header):]

    def logo(pixels):
        """The middle 300 rows, where the logo is."""
        return pixels[(HEIGHT // 2 - 150) * WIDTH * 3:(HEIGHT // 2 + 150) * WIDTH * 3]

    def level(pixels):
        """How bright the logo's red is: 229 at full opacity, 143 at 60%."""
        return max(logo(pixels)[0::3])

    def keep(name, pixels):
        """Save a frame with the test results."""
        subprocess.run(
            f"pnmtopng > {machine.out_dir}/{name}.png", shell=True, check=True,
            input=f"P6\n{WIDTH} {HEIGHT}\n255\n".encode() + pixels,
        )

    machine.wait_for_unit("multi-user.target")
    machine.succeed("plymouth --ping")

    with subtest("the logo pulses, and never fades out"):
        frames = {}
        deadline = time.monotonic() + 60
        # Until both ends of the pulse were seen (3 s when the machine keeps up).
        while time.monotonic() < deadline:
            pixels = frame("splash")
            assert tuple(pixels[:3]) == BACKGROUND, pixels[:3]
            frames[level(pixels)] = pixels
            if min(frames) <= 150 and max(frames) >= 222:
                break
            time.sleep(0.1)
        low, high = min(frames), max(frames)
        print(f"logo levels seen: {sorted(frames)}")
        keep("splash-1-brightest", frames[high])
        keep("splash-2-dimmest", frames[low])
        assert logo(frames[low]) != logo(frames[high])
        assert 222 <= high <= 229 and 140 <= low <= 150, (low, high)

    with subtest("the kiosk can take the display from a pulsing splash"):
        machine.succeed("plymouth quit --retain-splash")
        machine.wait_until_fails("pgrep plymouthd", timeout=10)
        (machine.out_dir / "splash.ppm").unlink()
  '';
}

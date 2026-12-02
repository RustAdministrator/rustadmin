# Set up the GNOME login-screen test VM

These steps use Virtual Machine Manager on the AMD Ubuntu 26.04.1 host. Open the host desktop through RustAdmin and keep an SSH session to the host available. The AMD host has 7 GiB of usable RAM. The guest starts with the Server installer and adds the GNOME packages after installation. [Ubuntu Server installation](https://documentation.ubuntu.com/server/tutorial/basic-installation/) · [Virtual Machine Manager](https://ubuntu.com/server/docs/how-to/virtualisation/virtual-machine-manager/)

## 1. Install the VM tools on the AMD host

Open Terminal **inside the AMD desktop**. Run the following as `vlad`.

```bash
sudo apt update
sudo apt install qemu-system-x86 qemu-utils libvirt-daemon-system libvirt-clients virt-manager
sudo adduser vlad libvirt
```

## 2. Download the Ubuntu installer on the host

```bash
sudo mkdir -p /var/lib/libvirt/boot
cd /var/lib/libvirt/boot
sudo curl -fL --retry 3 -O https://releases.ubuntu.com/26.04/ubuntu-26.04.1-live-server-amd64.iso
echo 'cc8a95cde20f6ced61a322420de00f10cc3c90ced545daa46cb9c1a117f1d927  ubuntu-26.04.1-live-server-amd64.iso' | sha256sum -c -
```

Continue when the checksum prints `OK`. The expected value is for the 26.04.1 AMD64 live server image. [Ubuntu release checksums](https://releases.ubuntu.com/26.04/SHA256SUMS)

## 3. Create the VM on the host

From the same graphical terminal, start Virtual Machine Manager with the new group membership. This works within the current desktop login.

```bash
sg libvirt -c 'virt-manager --connect qemu:///system'
```

1. Select **File → New Virtual Machine → Local install media**. Choose `/var/lib/libvirt/boot/ubuntu-26.04.1-live-server-amd64.iso`. If OS detection asks, select Ubuntu 26.04 or the newest Ubuntu profile listed.
2. Set the memory to **3584 MiB**, CPUs to **2**, and create a **40 GiB** virtual disk.
3. Name the VM **rustadmin-gdm**. Select the **default NAT** network. If prompted to start that network, accept. Select **Customize configuration before install**.
4. In the hardware list select **Video**, set its model to **Virtio** and apply. The default graphical console is sufficient. Select **Begin Installation**.

## 4. Install Ubuntu and GNOME inside the VM

In the **Virtual Machine Manager console window**, use the normal Ubuntu Server installation. Use the default DHCP network and the guest's 40 GiB virtual disk. Set the server name to `rustadmin-gdm`, the username to `vmtest`, and choose a password. Select **Install OpenSSH server**. Finish and reboot the guest. If it powers off, use the VM window's **Run** button.

Log in as `vmtest` in the VM console. Check that `hostname` prints `rustadmin-gdm` before running these commands **inside the guest**.

```bash
sudo apt update
sudo apt install ubuntu-desktop-minimal
sudo systemctl set-default graphical.target
sudo reboot
```

Keep automatic login disabled in the guest. On the next boot, its console should show the GNOME login screen. [Ubuntu minimal desktop package](https://packages.ubuntu.com/resolute/ubuntu-desktop-minimal)

## 5. Confirm the guest has a Wayland greeter

Leave the VM console at the login screen. In a terminal **on the AMD host**, find the guest's IP.

```bash
sudo virsh --connect qemu:///system domifaddr rustadmin-gdm
```

From that terminal, SSH to the address shown, omitting the subnet suffix. For example, if it shows `192.168.122.75/24`, run `ssh vmtest@192.168.122.75`. Run the following in the **guest SSH shell**.

```bash
seat_session=$(loginctl show-seat seat0 --property=ActiveSession --value)
loginctl show-session "$seat_session" -p Name -p Class -p Type -p Seat
```

The checkpoint is **`Class=greeter`**, **`Type=wayland`**, and **`Seat=seat0`**. Keep the VM console as the independent view of what the guest displays during RustAdmin tests. Final physical-monitor testing uses the AMD host's `DP-1`.

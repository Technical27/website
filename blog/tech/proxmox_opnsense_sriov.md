# ProxmoxVE + OPNSense with SR-IOV on a Dell R640

Skip to this section and this if you just want what works and you know all this already.

## What the hell does that even mean?

I have a Dell R640, that I use to run most of my main networking and important functions. I use OPNSense for a firewall, and services like homeassistant. Ideally you would run these on a dedicated appliance or baremetal, but I only have this one server with enough power to run all of these easily. My solution is to use Proxmox and run OPNSense and others as virtual machines or containers.

I'll only cover the SR-IOV parts of this setup in detail and related parts of Proxmox/OPNSense, but its mostly going to be a general overview.

## Why some call this forbidden

Doing this means your network is tied to the machine working and Proxmox's network stack function the way you expect it to. In my experience it is very stable, but it is also very easy to shoot yourself and spend hours fixing the mess. First point to consider is how to share the network with Proxmox and other guests and OPNSense.

The easiest solution is to use virtio's network device. Problem being is that virtio's network drivers in OPNSense are sometimes lacking and last time I tried, it wasn't optimal. It could be much better now, but I have always wanted to try SR-IOV. 

## Basics first
OPNSense on Proxmox is a known enough situation that I'll just give some quick pointers in the right direction

1. 8-10 total threads is about right for my setup since my network card since my network card has 4 hardware queues available in this case. Ideally I would also have a CPU with greater single threaded performance, but my final setup gives about 7Gb/s routing+firewall.
2. If you have multiple physical CPU sockets, confine the VM to the CPU with direct access to the network card to avoid cross NUMA penalties.
3. Turn off all hardware offloads, EXCEPT hardware VLAN filtering. My setup has the host using hardware VLAN filtering, so the guests must also use it to have working VLANs. Every other offload like LRO is useless for a router.
4. Receive side scaling (RSS), turn it on if your driver supports it, like Intel cards.

## SR-*what*?

Single Root IO Virtualization (SR-IOV), allows a physical PCI device to create virtual functions that can be used by a virtual machine for near native performance and hardware features.

The important terms to know is the PCI device is the physical function, and is also functional on the host system, creates one or more virtual functions that are passed through to guests who use special drivers to talk to the card much closer to how passing through a full device works.

It is a very cool feature on devices like graphics cards, but network cards also benefit at ever increasing speeds. Network cards can share the same interface between host and guest with near native performance and hardware features. In theory, a card that supports SR-IOV is all I need.


## SR-IOV in practice

My journey is made almost impossible with my guest OS being FreeBSD. It is an operating system with great capabilities, but the hardware support from some vendors in these more edge cases is a gamble. Here is a range of what I tried.

### Doesn't work

- BCM (that bad one) - FreeBSD driver doesn't support virtual functions, and the driver is so bad it didn't work with a card passed through (firmware might affect this)
- bnxt - FreeBSD driver claims to support virtual functions, but i never got this one to work at all, and updating to the driver from Broadcom requires a kernel patch to prevent the VM crashing on boot.

### Works

- Intel X520 - virtual functions only have 1 receive queue, otherwise works great
- Intel X710 - 4 receive queues per function, easily available and worked flawlessly

### May work (not personally tested)

- Mikrotik CHR instead of OPNSense - being Linux based, this would support virtio drivers better anyway
- Mellanox - these cards may have much better FreeBSD drivers
- Intel 800 series - 25G cards mainly, much newer and more expensive

Point being, just use Intel for your networking.

## My short lived celebration because of Dell

I got the setup working on a X710/I350 combination network card made for the special slot in these Dell servers, but noticed a nasty problem.

My fan speed was stuck over 33% and would randomly ramp up, where before it was at 15%. The issue had some mentions online, but I couldn't get it to go away after messing with the firmware and an iDRAC version. It would have been perfect since I also needed a regular gigabit ethernet for proxmox clustering.

In the end, I had to use a PCIe version of a Dell branded Intel X710 to get this bug to disappear, but since its a Dell version I can update the firmware easily.

## Configuration overview

A simple shell script and systemd service is all this setup needs to be persistent.

First is the script placed in `/root/start_sriov.sh`
```
#!/bin/sh

# ens1f0np0 is the physical function
# (insert router mac) is the mac address of the lan interface of OPNSense
# (insert guest mac) is the mac of each network device any container or vm in proxmox uses

# the link needs to be up to enable virtual functions, promiscuous mode is needed
ip link set ens1f0np0 up
ip link set ens1f0np0 promisc on

# give the virtual functions true promiscuous mode, needed for a router
ethtool --set-priv-flags ens1f0np0 vf-true-promisc-support on

# create 2 devices (only is used here)
echo 2 > /sys/class/net/ens1f0np0/device/sriov_numvfs

# setup the first virtual fuction for OPNSense and give it a mac address (virtual functions are given blank mac addresses and the setting does not persistent)
ip link set ens1f0np0 vf 0 trust on spoof off mac (insert router mac)

# add the router to the forwarding database, since we are combining with a linux software bridge
bridge fdb add (insert router mac) dev ens1f0np0

# repeat the line below for any extra container or vm
bridge fdb add (add guest mac) dev ens1f0np0
```

Next, the systemd service in `/etc/systemd/system/sriov_vfs.service`
```
[Unit]
Description=Enable SR-IOV
Requires=network.target
After=network.target
Before=pve-firewall.service

[Service]
Type=oneshot
ExecStart=/root/start_sriov.sh

[Install]
WantedBy=multi-user.target
```

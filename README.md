# Arctos Recorder

This repository will contain the system for automatically recording
and editing Jugger games and uploading them to Arctos.


## Objectives

This system aims to:
- remove the requirement for a camera operator
- eliminate tedious manual editing, compiling, and uploading of match
  footage
- make match footage available closer to real time!
  - let friends follow along and watch as it happens
  - let teams watch their games earlier (don't force them to wait
    until someone gets home and uploads)
- increase the odds that games are actually recorded!
  - reduce reliance on player-supplied phones, with their variable
    storage capacity and battery life
	
## Assumptions

- There is a (singular) power outlet available
- There is cell service.

## Requirements

The system shall:
1. get match footage on Arctos within 30 minutes of the end of the
   match (ie, live is not necessary. live would be nice but it doesn't
   really affect our actual goals)
2. capture all play in the footage.
3. upload footage that is edited to exclude non-game time.
4. be capable of capturing and uploading five fields worth of video at
   once on an internet connection from three or fewer phones
5. require less than 60 minutes of day-of setup for one person to
   record five fields.
6. have a BOM cost less than $ 1250 to initially purchase for five
   fields (can be reasonably paid off by a tournament over 3-ish years)
8. cost less than $ 25 per tournament day to operate.
9. not require any existing field infrastructure besides the two bullets
   listed in [[#Assumptions]]
10. not require any player-supplied hardware.

### Initial Decisions/Conclusions

A couple of things were immediately ruled out by these requirements:
- using player-provided phones. This is a lot of risk since we won't
  have hardware access for testing.
- single cameras: to get the whole field in view, the mount must be
  incredibly tall, making it very expensive and difficult to
  construct.
- separate cell uplinks at every field: this is a lot of hardware to
  purchase, plus a lot of recurring cost to pay for cell plans.
- non-centralized processing: generally, the more compute we can
  combine into the base station, the the system will be, since we
  won't have to buy a copy of the hardware for each field.

Given these, I decided on the architecture described below.

## System Overview

There is one central computer running the `bsw` (base software) app.
It is connected to a PoE (Power over Ethernet) switch, which has
ethernet cables to a camera rig on each field. The camera rigs run
the `csw` (camera software) app.

The central computer will be connected to the internet via a cell 
hotspot. On a field with good cell service, this provides 10-15 Mbps 
of upload bandwidth, which is enough for one 4-6Mbps live stream 
plus uploading the recordings. For more fields, options are:
- bond multiple phone's hotspots together, with openmptcprouter or
  similar
- don't live stream and just provide the match recordings
- just save the match recordings and upload then at the end of the day
  over wifi
- some combination of the above

Live streams also look surprisingly decent even at very low bitrates;
a 2Mbps stream is not out of the question. Especially given that the 
full-resolution video is still being recorded and published, it's 
quite good.

The camera rigs will be mounted on 2.7m tripods and spaced at least 1m
away from the edge of the field. They will have:
- a Raspberry Pi 5 with 2GB+ RAM
- a PoE HAT
- two wide angle CSI cameras
- a USB microphone
- a cooling system (copecopecope)

The mounting height and distance were chosen based on the availability 
of cost-effective tripods; a different height can work but may require 
a different minimum distance from the field and different camera 
positions. Requirement 2 (to capture all play in the footage) means that 
we need a much taller tripod than normal, because we need to be able to
see above the near players to the other side of the field.

The system looks like this:
<img width="720" alt="camera rig image" src="https://github.com/user-attachments/assets/18a3816f-19eb-4d7d-87cd-c3da7d7b8fed" />

### BOM

The full hardware BOM is as follows:

| part                              | qty     | cost (ea) | source                                                                                                        |
|-----------------------------------|---------|-----------|---------------------------------------------------------------------------------------------------------------|
| Pi 5 1GB                          | 1/field | 45.00     | [PiShop](https://www.pishop.us/product/raspberry-pi-5-1gb/)                                                   |
| Pi 5 PoE HAT                      | 1/field | 20.95     | [PiShop](https://www.pishop.us/product/poe-hat-g-compatible-with-raspberry-pi-5-cm5-5v-5a-output-802-3af-at/) |
| wide angle CSI camera             | 2/field | 30.00     | [Amazon](https://www.amazon.com/dp/B0C5D97DRJ)                                                                |
| RPi active cooler                 | 1/field | 5.00      | [DigiKey](https://www.digikey.com/en/products/detail/raspberry-pi/SC1148/21658255)                            |
| USB microphone                    | 1/field | 8.99      | [Amazon](https://a.co/d/05wimx7k)                                                                             |
| NVMe HAT                          | 1/field | 11.12     | [Amazon](https://a.co/d/0exWcgS4)                                                                             |
| NVMe SSD                          | 1/field | 26.39     | [Amazon](https://a.co/d/00IxWbQR)                                                                             |
| 100ft ethernet cable              | 1/field | 21.99     | [Amazon](https://a.co/d/095YrWB3)                                                                             |
| 2.7m tripod                       | 1/field | 28.99     | [Amazon](https://a.co/d/0ddiRQrY)                                                                             |
| M3x12mm cap head screw            | 4/field | 0.0587    | [McMaster](https://www.mcmaster.com/91290A500/)                                                               |
| M3x12mm flat head screw           | 4/field | 0.0363    | [McMaster](https://www.mcmaster.com/91420A122/)                                                               |
| M2x12mm screw                     | 8/field | 0.0587    | [McMaster](https://www.mcmaster.com/91292A834/)                                                               |
| M2 hex nut                        | 8/field | 0.0306    | [McMaster](https://www.mcmaster.com/90591A265/)                                                               |
| M2 washer                         | 8/field | 0.0272    | [McMaster](https://www.mcmaster.com/93475A195/)                                                               |
| 1/4"-#20 heat-set threaded insert | 1/field | 0.25      | [Amazon](https://a.co/d/0e3IGgWV)                                                                             |
| M3 heat-set threaded insert       | 1/field | 0.0699    | [Amazon](https://a.co/d/0cErWww3)                                                                             |
| printed enclosure parts           | 1/field | 3.00      | 3dp, ~125g                                                                                                    |
| 8-port 120W PoE Switch            | 1       | 39.99     | [Amazon](https://a.co/d/02OrRrvX)                                                                             |

CAD for printed components coming soon. These are all the prices 
that I bought the parts at; they may have changed since.

This gives a theoretical BOM cost of $233.06 per field, plus the
$39.99 PoE switch. This is technically under budget; it doesn't
include taxes or shipping and assumes fasteners have no MOQ, but
that's close enough for me.

The stated budget *was* set kind of arbitrarily, but having a goal makes 
sure scope and cost creep don't get the best of me.


### High-Level `csw` logic

1. wait for base station to connect. it will be available on a known
   domain.
2. make a request to the base station to register this camera.
   - send ID info, camera calibration, sync time with base station.
3. start the [low-res] stream. 1536×864 @ 30fps is typical. mjpg, low
   jpg quality. 
4. poll at 1hz for match/point status on this field.

When a match is going, start recording timestamped frames to an
$n$-second ring buffer. Once a frame gets to the end of the
buffer, if it was not within $\Delta t$ of a point, discard it.

If it was a part of a match, write (append) it to a file. Importantly,
every time a frame is dropped, a new file is made. That way, every
file is contiguous video/audio. For each file, the start and end
timestamps will be saved.

Each camera will run at a resolution of 2304x1296 at 56 frames per
second and ten bit color depth. This gives a net data rate of

$$
(2304 \times 1296 \,\mathrm{pixels})\left(\frac{56\, \mathrm{frames}}{\mathrm{seconds}}\right)\left(\frac{10 \,\mathrm{bits}}{\mathrm{pixel}}\right)=1.67\mathrm{Gbps}
$$

this is a total of 3.25 Gbps for two cameras. Assuming we get at least
5x compression from jpeg (which should be easily achievable at a
reasonable quality level), this is 0.67Gbps of data to store. If we
take $\Delta t = 10\mathrm{s}$, we get that our buffer will be
836MB. We have 2gb of ram, so this should be feasible.

Each point gets uploaded to the base station once it ends, while the
match goes on recording. Once the match ends and the base station
confirms receipt of all of it, the files are deleted from the camera.

### `bsw` logic

`bsw` will:
- poll Arctos for match data and relay it to the cameras 
- present a UI for:
    - calibrating the cameras
    - viewing the streams
    - mapping cameras to fields on Arctos
- optionally stream the low-quality live stream over rtmp
- receive match video clips and upload them to a server. This will
  either happen as soon as they are received, or at a later time (ie,
  just leave the videos on disk and then upload them at the end of the
  day).

The other key feature is panorama stitching. There are two
operating modes: local and cloud stitching. For local stitching, `bsw`
stitches the low-quality streams live before streaming them, and stitches 
the video clips before uploading directly to Arctos. For cloud stitching 
mode, a separate server handles the heavy compute task of stitching and
concatenating all the videos. This helps when the base station has no GPU,
but also when the base station must not consume a ton of power (for 
example, if the system is powered by a portable battery)

### Algorithms

Okay so there's all the plumbing but there are also some nontrivial
algorithms to get this stitching to work. I'm totally stealing all
this from the 106a labs that Kush developed this semester plus cs180
lab2. I've been relearning all the basic CV stuff so i dont look
clueless when students ask for help...

Anyway. here's what happens live as we stitch:

1. Undistort. Just the OpenCV fisheye model. (fit with the normal
   checkerboard calibration. this calibration also gives the intrinsic
   camera parameters.)
   - implemented a custom optimizer for this (just L-M, damped
     newton's method) bc opencv was so ass??
2. Reproject onto a single cylindrical image "plane"
3. stitch the two sides together along a seam in the middle of the
   overlap. Use multiresolution blending as described by [Burt and Adelson, 1983](https://www.cs.princeton.edu/courses/archive/fall05/cos429/papers/burt_adelson.pdf).

In order to figure out the cameras' orientations relative to each
other, there's also a whole cailbration procedure:

1. undistort
2. use SIFT to find keypoints
3. run RANSAC to align the image planes in roll, pitch, yaw, and
   relative scale. (this does make it deviate from the fitted focal
   length from the checkerboard calibration, but that's okay because
   this lets us ensure that they actually match correctly. if the
   scale was off by even just a little it looked really bad)
   
Yay!

And through the magic of `claude-opus-5-5-xhigh`, I can convert my
horribly non-performant python code from lab into beautiful
GPU-optimized Rust! How wonderful!


## Usage & Details

The workspace has these crates:

- `protocol`: the types and HTTP API shared by the cameras and the base
  station.
- `arctos`: the Arctos API client.
- `stitching`: rendering recordings and stitching live previews on the
  GPU, shared by `bsw` and `ssw`.
- `calibration`: fitting lenses to pictures of a chessboard and aligning
  a rig's cameras from what they both see (OpenCV), for `bsw`.
- `csw`: the camera software. Linux/libcamera only, so it is
  cross-compiled for the Pi in Docker (see Packaging) and is not a
  default workspace member.
- `bsw`: the base station desktop app (Dioxus). Building it needs the
  OpenCV development files and libclang (`libopencv-dev libclang-dev` on
  Ubuntu). Running it from source needs `ffmpeg` on the `PATH` (the
  packages bring their own, next to the executable) and a GPU when
  stitching locally.
- `ssw`: the cloud stitching server, run as a Docker container on a GPU
  server (see `ssw/Dockerfile`) or on Modal (see `ssw/app.py`).

```sh
just bsw          # run the base station
just deploy-csw   # install the camera software's package on the Pi (ssh host `ar-sn1`)
just csw-logs     # follow its logs
just ssw-image    # build the cloud stitching server's Docker image
just ssw-serve    # run it on Modal, rebuilding as the code changes
just ssw-deploy   # deploy it on Modal
```

### The camera network

The cameras and the base station share a wired network with no router:
every device gives itself a self-assigned (link-local, 169.254.x.x)
address. Cameras find the base station by broadcasting on UDP port 7701
and then talk to it on TCP port 7700.

Windows and macOS give a port a self-assigned address by themselves. On
Linux, NetworkManager instead keeps waiting for a DHCP server, so choose
the port the cameras are plugged into under Settings > Camera network;
bsw gives that port a profile of its own ("Arctos Recorder cameras").

The packages open the two ports to self-assigned addresses only: the
Ubuntu package adds ufw rules if ufw is installed, and the Windows
installer adds a firewall rule for bsw. macOS asks to allow local
network access the first time bsw runs.

In the app's Settings, sign in with Arctos (as an organizer of the
tournament) and enter the tournament slug. Cameras show up under Cameras
while they are on the network; assign each a field and it records that
field's matches. A camera keeps recording a match until it hears the
match ended; if it records one its field isn't (say the base station
restarted and missed the end), its box says so, and Stop recording
finishes it with the points it knows. The camera uploads each point
once it ends, and when the match ends
the base station stitches it (or has the cloud server stitch it) and
uploads it to the match on Arctos (see Jobs). One recording can be
stitched while another uploads, and stitching gives way to the live
previews, so it slows down while they are being stitched. The recording
is deleted from the base station only once the video is on Arctos. Each camera's
stitched live preview can be live streamed, as chosen in its box:

- **RTMP** restreams it to a server such as YouTube Live's: enter the
  server's URL and the stream key it gives you.
- **Virtual camera** shows it on the base station as a camera, for
  programs such as OBS, and its sound as an audio device named
  `Arctos-<camera>` (record its monitor). It is stitched on the base
  station even when stitching in the cloud. Virtual cameras are
  v4l2loopback devices, so this is Linux only; make some once with, e.g.,

  ```sh
  sudo apt install v4l2loopback-dkms
  sudo modprobe v4l2loopback devices=4 video_nr=20,21,22,23 exclusive_caps=1 \
    card_label="Arctos 1","Arctos 2","Arctos 3","Arctos 4"
  ```

  (add the options to `/etc/modprobe.d/` to keep them across restarts;
  other programs' loopback devices, such as a phone webcam's, need their
  own labels there too), then choose one in the camera's box.

Only a camera live streaming (or being calibrated) streams its previews
and audio to the base station, leaving the network to the uploads;
otherwise its box shows the last preview, and Request preview has it
send a new one. Test mic has the camera send its audio for the test, and
the mic box turns red while the camera can't capture the microphone.

**Stream only** in a camera's box has it record no matches and instead
stream every frame at full resolution (2304 by 1296 a side, 56 fps) all
the time, about 550 Mbps at the default quality: within a camera's
gigabit link, but two such cameras fill a gigabit base station port.

The Live Stream settings set the width of the stitched live previews and
the streams' bitrate, and the size and JPEG quality of the previews the
cameras send, which are stitched into them. Bigger, finer camera frames
make sharper streams but take more of the cameras' CPU and of the
network. A camera recording a match changes size once the match ends,
and its previews pause for a moment while it does.

Under Resource Usage in the Settings:

- **Stitch later** keeps recordings on the base station until you stitch
  them (or send them to the cloud server) from the Jobs pane.
- **Upload later** keeps stitched videos until you upload them from the
  Jobs pane.

The cloud server uploads what it stitches, so when stitching in the cloud
the two are one option, **Stitch and upload later**.

Under Recordings, **JPEG quality** is how finely the cameras compress the
frames they record (higher takes more of their CPU, so they may drop
frames, and makes bigger uploads), and **Video quality** is how finely
stitched videos are compressed, wherever they are stitched. **Before
points** and **After points** are how much of what happens around each
point the videos include. The cameras hold every frame for **Camera
buffer** before keeping or discarding it, so it has to be longer than
Before points by however long Arctos takes to tell them a point has
started (each camera's **Point delay** in Performance: the base station
reads the scoreboard twice a second, keeps its clock matched to Arctos's
the way referees' phones do, and hands a new point to the cameras at once);
a longer one
takes more of their memory. Before points is kept shorter than Camera
buffer; they default to 3 and 6 seconds.

Window > Performance opens a pane on the left showing this computer's
CPU, memory and NVIDIA GPU use, and each online camera's CPU, memory,
disk, temperature, how late the start of a point typically reaches it,
and the share of frames it lost over the last 10 seconds.
Window > Logs shows the app's recent log output below it, newest first,
to search by several terms at once; the packaged app's output appears nowhere
else.

The scoreboard overlay is drawn onto the stitched videos and live
previews wherever they are stitched. Recordings use Arctos's renderings
of each state of the match's scoreboard; live previews use screenshots
of the live scoreboard page taken by a headless browser: `$CHROMIUM` if
set, otherwise an installed Chrome, Chromium or Edge, otherwise Chrome's
headless shell, which bsw downloads the first time it needs it. Snap
installs (Ubuntu's Chromium) are passed over for the download. Extra
browser flags go in `$CHROMIUM_FLAGS`.

bsw and ssw talk to <https://events.californiajugger.org> unless these
are set:

| Variable | Meaning |
|---|---|
| `ARCTOS_URL` | Another Arctos server, e.g. `http://127.0.0.1:5000` |
| `ARCTOS_CF_ACCESS_CLIENT_ID` | Cloudflare Access service token id, for servers behind Cloudflare One |
| `ARCTOS_CF_ACCESS_CLIENT_SECRET` | ... and its secret |
| `ARCTOS_CLIENT_ID` | bsw's OAuth client id on that server (defaults to the one it was built with) |

To sign in, bsw must be registered on the Arctos server (Developers,
then "Your apps") as a public app with the redirect URI
`http://127.0.0.1/callback`. Build it with `ARCTOS_CLIENT_ID` set to the
app's client id to make that the default.

### Cloud stitching

Run ssw on a host with an NVIDIA GPU and the NVIDIA Container Toolkit:

```sh
SSW_TOKEN=<secret> docker compose -f ssw/compose.yaml up -d --build
```

To run it on Modal, create a secret named `ssw` with `SSW_TOKEN` and,
when you need them, the `ARCTOS_*` variables from the table above:

```sh
just ssw-deploy
```

`just ssw-serve` is that deployment with a temporary URL, rebuilt as the
code changes. Either command prints an `https://….modal.run` URL. The
server is one L4 and scales to zero after 20 idle minutes.
A live preview or an upload keeps it running.

Then, in bsw's Settings, choose "In the cloud" and enter the server URL
(`http://<host>:7800`, `https://` behind a TLS proxy, or the Modal URL)
and the token.
Recordings go up in chunks of at most 64 MiB, so the server can sit
behind Cloudflare's proxy or a Cloudflare Tunnel, which reject request
bodies over 100 MB. Recordings are then sent to the
server, which stitches them, uploads them to Arctos, and deletes them.
The server never sees your Arctos sign-in: bsw hands it short-lived
access tokens, which it only keeps in memory. Each camera's previews are
forwarded to the server too, which stitches them and restreams them to
the camera's RTMP URL. Nothing on the server needs to persist; bsw sends
again any job the server has lost.

### Calibration and cooling

A camera sends the base station the calibration at
`/etc/csw/calibration.json` on the Pi (a `stitching::geometry::Calibration`
at the recording resolution); `deploy/calibration.json` holds the lenses'
nominal values and the cameras' nominal mount.

To calibrate a camera from the base station, press Calibration… on the
camera. Its window walks through
focusing the lenses, fitting each lens to pictures of a chessboard,
entering how the cameras are mounted, aligning them from what they both
see, and choosing the view and blend. What it saves overrides the
calibration at `/etc/csw/calibration.json`, and is sent to the cloud
server along with live previews and recordings.

The camera keeps this setup, along with its swapped sides, microphone,
lens positions and output shape, in `/var/lib/csw/setup.json`, so any
base station it connects to stitches it the same way. When a camera
connects, its setup replaces the base station's copy in `settings.json`;
a camera that keeps none is given the base station's copy. Each base
station keeps its own field, stream server and stream key for a camera,
and the chessboard pictures and alignment its Calibration window starts
from.

A camera autofocuses the first time it connects and whenever Focus is
pressed (once it isn't recording); its lenses are then held there. A
lens magnifies the image by about 0.18% per unit of libcamera's lens
position as it focuses closer, so each lens's calibration records the
position it was measured at and is rescaled to where the lens is held.
Calibrations from before focus was recorded count as measured at 1.0,
where libcamera held the lenses until then.

The Pi needs active cooling: once it throttles, the ISP can't keep up
with two cameras at 56 fps and frames are dropped. csw logs each
camera's frame rate and dropped frames every 30 s.

### Packaging

Everything is built on Linux in Docker except the Mac app: Apple's SDK
may only be used on Apple hardware, so `deploy/macos/bundle.sh` runs on
a Mac, Intel or Apple Silicon, and builds one app for both (it needs
Xcode's command line tools, Rust, CMake and NASM). The base station
builds take the client id of bsw's app on
Arctos (see above), which the app signs in with unless `ARCTOS_CLIENT_ID`
is set when it runs.

```sh
just package-linux <client id>    # target/package/arctos-recorder_<version>_amd64.deb
just package-windows <client id>  # target/package/arctos-recorder-<version>-setup.exe
just package-macos <client id>    # target/package/ArctosRecorder-<version>.dmg (on the Mac)
just package-csw                  # target/package/arctos-recorder-camera_<version>_arm64.deb
just pi-image                     # target/package/arctos-recorder-camera-<version>.img.xz
```

- The Ubuntu package is built on Ubuntu 22.04 and installs on 22.04 and
  later: `sudo apt install ./arctos-recorder_<version>_amd64.deb`.
- The Windows installer uses the WebView2 runtime that comes with
  Windows 10 and 11.
- The Mac app is signed ad hoc rather than with a developer
  certificate, so macOS asks to approve it (System Settings > Privacy &
  Security > Open Anyway) and to allow local network access, again
  after each update.

The base station packages link OpenCV statically (`deploy/opencv.sh`)
and bring their own ffmpeg: 8.1 on Linux and Windows, since ffmpeg 9's
NVENC needs NVIDIA's 610 driver or later.

### Camera image

`just pi-image` writes Raspberry Pi OS Lite (trixie) for a Pi 5 with the
camera software. Write it to the SD card with `xzcat <image> | sudo dd
of=/dev/<card> bs=4M`, or with Raspberry Pi Imager's "Use custom"
without OS customisation, which would replace the image's first-boot
setup. On its first boot a camera:

- names itself `ar-` and the last six hex digits of its serial number;
  the base station knows the camera by this name;
- gives its Ethernet port a self-assigned address;
- turns on SSH for the user `ar`, with the password `ar` (or
  `CAMERA_PASSWORD` when the image was written): `ssh
  ar@ar-<serial>.local`;
- installs the camera software with the nominal calibration.

Wi-Fi and Bluetooth are turned off, and the two cameras are set up as
imx708 sensors on the Pi's two camera ports rather than auto-detected. To
update a camera's software, `just deploy-csw ar@ar-<serial>.local`.

Raspberry Pi changes libcamera's ABI without changing its soname, so the
camera software is built against the image's very libcamera, and its
package won't install alongside another. Moving to a newer Raspberry Pi
OS means changing the release in `deploy/pi/image.sh` and the libcamera
version and checksums in `deploy/pi/Dockerfile` together. The package
carries that libcamera's tuning for the cameras with temporal denoise
taken out, as it costs the ISP more memory bandwidth than two cameras
leave (see `deploy/pi/package.sh`).

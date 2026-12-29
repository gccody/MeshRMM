# Drawing, capturing and typing at the macOS login window

How a program gets to use the screen, keyboard and pointer of a Mac before
anyone signs in. Nothing here is specific to MeshRMM: it is written for anyone
who builds remote access, assistive or kiosk software. How MeshRMM uses it is
in [macOS Agent](macos-agent.md#processes).

## In short

A program that runs at the login window needs an **empty Mach-O section named
`__CGPreLoginApp,__cgpreloginapp` in its main executable**. Without it macOS
can refuse the program's connection to WindowServer, and logs:

> This program is not permitted to connect to or launch Window Server before
> login

In C, Objective-C or C++:

```c
__attribute__((used, section("__CGPreLoginApp,__cgpreloginapp")))
static const char pre_login[] = "";
```

Only the name counts, not what the section holds. The section gives no
permissions: the program still needs to be started in the right session and to
be allowed to record the screen and post input ([below](#what-else-is-needed)).

## Where this comes from

We found no Apple documentation of the section. Apple's technote on daemons
and agents, [TN2083][tn2083], and its [PreLoginAgents][sample] sample don't
mention it. It isn't a secret either:

- Apple's own programs carry it. On macOS 27.2.1 they include `loginwindow`,
  `SecurityAgent`, `ScreensharingAgent`, `hidd` and `screencapture`. Apple's
  published source shows it as linker flags in the [IOHIDFamily][iohid]
  project.
- [Chromium][chromium] (Chrome Remote Desktop), [RustDesk][rustdesk] and
  [Deskflow][deskflow] have it too.

As it's undocumented, Apple may change it in any release.

## What macOS does with it

Read from the disassembly of SkyLight, the private framework behind
CoreGraphics' window server calls, on macOS 27.2.1 (Apple silicon):

1. When a process connects to WindowServer before login, SkyLight runs a check
   **inside that process**, `app_permitted_to_connect_or_launch`.
2. The check passes if the Mac runs from an installer disk, or if the main
   executable has the section.
3. Otherwise it logs the message above, once, and SkyLight denies the process
   every later WindowServer connection too. Trying again in the same process
   doesn't help; it has to start again.

We compared builds of the MeshRMM Agent, run by the same launchd job at the
login window of the same Mac:

| Build | macOS 26.5 SDK | macOS 27 SDK |
| --- | --- | --- |
| Without the section | Refused | Refused |
| With the section | Runs | Runs |

The SDK made no difference, and neither did granting the privacy permissions
to a build without the section. Code signing was ad hoc throughout; we haven't
tried a Developer ID.

**Don't take a small test program as proof that you don't need it.** Our test
programs of a few lines connected without the section, on the same Mac where
the full Agent was refused. We don't know why. Other projects report a
half-working state, where the screen can be captured but every click and key
is dropped. Test the real program.

## Adding the section

Each of these was built and checked on macOS 27.2.1, except for Xcode's
setting.

**In the source** (C, Objective-C, C++): as above. `used` keeps the compiler
and the linker's dead stripping from removing it.

**Rust:**

```rust
#[used]
#[unsafe(link_section = "__CGPreLoginApp,__cgpreloginapp")]
static MAY_RUN_BEFORE_LOGIN: u8 = 0;
```

**With the linker**, for any language:

```sh
cc main.c -Wl,-sectcreate,__CGPreLoginApp,__cgpreloginapp,/dev/null
rustc main.rs -C link-arg=-Wl,-sectcreate,__CGPreLoginApp,__cgpreloginapp,/dev/null
swiftc main.swift -Xlinker -sectcreate -Xlinker __CGPreLoginApp \
  -Xlinker __cgpreloginapp -Xlinker /dev/null
```

In Xcode, put `-sectcreate __CGPreLoginApp __cgpreloginapp /dev/null` in
**Other Linker Flags**.

It has to be in the **main executable**: in a dynamic library that the program
loads, it isn't found. It survives `strip` and Rust's link-time optimization.

Check the finished program, best in a test, since nothing else notices when it
goes missing until someone tries the login window:

```sh
otool -l MyApp.app/Contents/MacOS/MyApp | grep __cgpreloginapp
```

## What else is needed

- **The right session.** Install a launchd agent in `/Library/LaunchAgents`,
  owned by root, whose `LimitLoadToSessionType` includes `LoginWindow`:

  ```xml
  <key>LimitLoadToSessionType</key>
  <array><string>Aqua</string><string>LoginWindow</string></array>
  <key>RunAtLoad</key><true/>
  <key>KeepAlive</key><true/>
  ```

  launchd runs it as root at the login window, and as the user in their
  session. A launchd daemon isn't in a graphical session.
- **Privacy permissions** for the app: Screen & System Audio Recording to
  capture, and Accessibility to post input and to read or fill the fields.
  They apply to the whole Mac, so the ones given in System Settings count at
  the login window. macOS ties them to the code signature.
- **A window server to connect to.** launchd may start the agent before the
  login window's session is ready. `CGSessionCopyCurrentDictionary` returns
  null then; exit, and let `KeepAlive` start the program again.

## What to expect there

Seen on macOS 27.2.1:

- ScreenCaptureKit captures the login window. The first time, macOS puts its
  own prompt over it, that the app "is requesting to bypass the system private
  window picker". Capture works meanwhile, and a click that the program itself
  posts can choose **Allow**.
- `CGEventPost` moves the pointer, clicks and types, into the password field
  too. The Accessibility API can set the name and password fields.
- **There is no clipboard.** `+[NSPasteboard generalPasteboard]` returns nil,
  though its declaration says it can't. Code that trusts the declaration can
  crash; Rust's `objc2` panics.
- **Displays come and go at a sign-out.** On a Mac with its lid closed, macOS
  replaced its virtual display several times within seconds. ScreenCaptureKit
  sometimes reported no error and sent black from then on. Compare the display
  you capture with `CGGetOnlineDisplayList`, and start again when it's gone.
- **After a sign-in, launchd can hold back the user's agent**, as it does
  while the Setup Assistant of a first sign-in shows.
  `launchctl kickstart gui/<uid>/<label>`, run as root, starts it.
- **FileVault's unlock screen after a restart isn't the login window.** macOS
  hasn't started yet, so no program can run there.

## Testing it

Fast user switching to the login window is enough, and keeps your apps open.
Then read the log over SSH:

```sh
log show --last 2m --predicate 'eventMessage CONTAINS "before login"'
```

[tn2083]: https://developer.apple.com/library/archive/technotes/tn2083/_index.html
[sample]: https://developer.apple.com/library/archive/samplecode/PreLoginAgents/
[iohid]: https://github.com/apple-oss-distributions/IOHIDFamily/blob/main/IOHIDFamily.xcodeproj/project.pbxproj
[chromium]: https://chromium.googlesource.com/chromium/src/+/refs/heads/main/remoting/host/entry_point.cc
[rustdesk]: https://github.com/rustdesk/rustdesk/blob/master/.cargo/config.toml
[deskflow]: https://github.com/deskflow/deskflow/blob/master/src/lib/platform/OSXComputer.mm

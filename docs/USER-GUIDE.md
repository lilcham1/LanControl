# LanControl — user guide

LanControl lets you choose which internet connection each program uses on this PC:
Ethernet, Wi‑Fi or a phone tether. For example, Dota can stay on Ethernet while
a Steam download goes over the phone, or a download can be spread over several
connections at once.

## Starting it

Unzip the download to a folder in `C:\Program Files`, for example
`C:\Program Files\LanControl`, and run `lancontrol.exe`. Windows asks for
administrator rights, because LanControl uses a packet driver (WinDivert) to steer
traffic. The driver files
(`WinDivert.dll`, `WinDivert64.sys`) must sit next to `lancontrol.exe`.

Only one copy of LanControl runs at a time. Starting it again just brings up the
window of the copy that is already running.

## The window

The pill at the top right says what LanControl is doing:

| Pill | Meaning |
|---|---|
| **Starting…** | LanControl is getting ready. |
| **Routing on** | Your rules apply. |
| **No rules** | There is nothing to do: every program uses Windows' default connection. |
| **Rules paused** | You have paused all your rules. Every program uses Windows' default connection. |
| **Anti-cheat mode** | LanControl routes without its network driver, and the driver is not loaded. |
| **Restart needed** | Anti-cheat mode is on, but the driver is still loaded. Restart your PC before you play. |
| **Stepped aside** | You have rules, but they don't apply now because something went wrong. Every program uses Windows' default connection. |

The **gear** next to it opens the settings: Add rule, Start with Windows, Anti-cheat mode,
updates and the log folder.

The window follows Windows' light or dark mode.

### Connections

Each connection has a card with its name, its download (↓) and upload (↑) speed
now, and a graph of the download speed over the last 30 seconds. Labels on the
card:

- **Default**: every program without a rule uses this connection. To choose
  another one, click **Make default** on its card. Programs that run move there
  too: games go on, and downloads that are already open finish where they are.
  **Default ×** marks a default that you chose; click it to let Windows choose
  again. Your choice is kept while LanControl is closed, but only works while it
  runs. If the connection is gone, Windows' own choice is used until it is back.
  To move a game during a match, switch the game itself under **Apps** instead:
  only then can LanControl keep its server from losing it.
- **Up**: it works.
- **No internet**: the adapter is on, but it is not connected to a router that
  leads to the internet. This is usual for virtual adapters. LanControl doesn't
  send a rule's traffic there.
- **Down**: it is not connected.

Each connection has its own colour, on its card and in your rules. Grey means
that it can't be used now. The colours stay the same while LanControl runs, but
can differ after a restart.

Adapters that are down and not used in a rule are tucked away under **Other
adapters**. Click it to see them.

**IP addresses are hidden** (`••••••••`), so you can share a screenshot. The eye
button next to **Connections** shows or hides them. They are hidden again when
you close the window to the tray or restart LanControl. LanControl's log file does
contain addresses, so look through it before you send it to someone.

### Phone data

With a phone connected, a line below the connections shows how much data went
over it this month. Click **Set limit** to be warned at 80% and at 100% of a
limit, also with a Windows notification. LanControl only warns; it does not stop
the data.

Click **Show apps** to see which programs used it, most first, and how fast each
one goes now (download and upload together). LanControl counts this only while it
runs and a phone is connected, also in Anti-cheat mode. **Everything else** is
the rest of the total: smaller programs, Windows itself, and what was used while
LanControl was closed or before version 1.3.0.

- Set the day on which your phone plan's month starts.
- Set **Used so far** to what your phone company says, for example when you
  start in the middle of a month.

The count covers everything that this PC sends and receives over a USB tether,
also while LanControl is closed, and over an iPhone's Wi‑Fi hotspot while LanControl
runs. Other Wi‑Fi hotspots look like any Wi‑Fi to LanControl and are not counted.
What the phone uses itself is not counted either, and your phone company may
count a little differently.

### Apps

The list shows the games and apps you are using now: every running game, and
every program that has, or has had, a window. Windows' own programs and
background helpers are left out. **Default connection** means that LanControl
leaves the app alone. Click it and pick a connection, and the app uses that one
from then on, also the next time it runs. **Use more than one…** spreads it over
several. This choice is a *rule*. Apps with a rule are at the top, and stay in the
list while they are closed.

### Rules

Each row is one rule: a game, app or program and the connections it uses. The
pencil changes the rule, and the bin removes it after you confirm with **Yes**.
Point at a name to see what it covers on your PC, or at a grey connection to see
what is wrong with it. Programs without a rule use Windows' default connection.

To **switch a rule to another connection**, click the connection in its row and
pick another one. You don't have to unplug anything. It works while the program
runs, also for a match in progress: the game keeps running and its traffic goes
the other way from then on. The game's server sees a new address, as when you pull a cable: most
games go on, but one that does not accept that may reconnect or leave the match. If its server
only answers on the old connection, LanControl puts the match back there after
about four seconds and tells you. A switch can freeze a game for a second or two,
while it finds its server again. Rules for more than one connection are changed with the pencil.

The **pause** button switches a rule off without losing it; the same button
switches it on again. While a rule is paused, its program uses the default
connection, as if there were no rule. What is running moves there too. While no
rule sends anything over another connection than the default one, LanControl does
not touch your traffic at all.

### Adding a rule

Only needed for a program that is not in the list, or before you start it.

1. Click the gear, then **+  Add rule**, or press Ctrl+N.
2. Pick the game or app. The list has your installed games, then your apps, then
   other programs that are running now. Type in the search box to narrow it;
   Enter then picks the highlighted one. Use **Browse…** to pick any `.exe` that
   is not in the list. See [What a rule covers](#what-a-rule-covers).
3. Pick where its traffic goes:
   - **one connection** (for example the phone tether), or
   - **two or more**, which makes the rule Combined. Each new connection the
     program opens goes to one of them, weighted by how fast each one is and how
     busy it is now. Programs that open many connections at once (Steam, torrent
     clients, download managers) can get close to the combined speed. **Keep
     same site on same connection** (on by default) sends everything for one
     server over the same connection, so sites that log you out when your
     address changes keep working.
4. Click **Save**. The rule applies straight away. If there already was a rule
   for the same, this one replaces it; the panel says so before you save.

**Cancel** or Esc closes the panel without saving. When you change a rule, its
program stays the same, so the panel opens at the connections. A connection that
is unplugged or gone stays in the rule, shown in grey, until you untick it.

A rule applies right away, also to a program that already runs: LanControl
closes the program's connections that are on another connection, and the
program opens new ones on the right one. Browsers, Steam and most apps do that by
themselves, so you notice at most a short pause. Game traffic and calls (UDP) are
sent the other way without closing anything. The same happens when a rule's
connection comes back, for example when you plug in your phone during a match.
If the phone goes during a match, the match moves to the default connection. A cable
that you plug in or pull while a rule has moved the match does not end it either.
Programs without a rule keep the connections they have open.
IPv6 connections of the TCP kind keep their connection until they end, because
Windows does not let LanControl close them.

If none of a rule's connections can be used, the program uses Windows' default
connection until one is back.

#### What a rule covers

A rule for a game or app covers **every program in its folder**, so it includes
helper programs and keeps working after updates. The panel says which folder.

A rule covers **one program file** only if you picked it with **Browse…** or from
the running programs, or if its folder also holds other things. Steam is such a
case: its games can be in its folder, so a rule for Steam is for Steam's own
downloads and not for your games.

If several rules fit a program, the closest one counts: first one for exactly
that file, then the one for the innermost folder. If that rule is paused, no
other rule takes over.

LanControl finds games from Steam, Riot, Xbox and Ubisoft, and apps in the Start
menu. Games from other stores are often in the Start menu too. It only looks at
files on this PC. Apps from the Microsoft Store appear only while they run, and
a rule for one can stop matching when the app updates.

#### Windows Update

Pick **Windows Update and Store** in the list to choose the connection for
Windows' updates. The same parts of Windows also download apps for the Microsoft
Store and the Xbox app, so the rule is for those too.

#### Games with strict anti-cheat

Some games have an anti-cheat that may not accept LanControl's network driver.
While [Anti-cheat mode](#anti-cheat-mode) is off, these are greyed out and marked
**Needs Anti-cheat mode**, and they cannot get a rule. Turn on Anti-cheat mode
first; then they are marked **Anti-cheat** and can get one. The mark is a hint: a
game without it can have an anti-cheat that LanControl does not know.

**Devices on your home network**, such as a printer or a network drive, stay
within reach of a program with a rule. If the connection you chose is not on
that network (a phone, for example), the program reaches them directly over your
default connection. This works for the network that your default connection is
on.

> Tip: leave games on your default connection for the best ping. Programs
> without a rule are only watched by LanControl, never rerouted.

### Anti-cheat mode

With this switch on, LanControl never loads its network driver, also not when it
starts with Windows. It uses Windows' own routing table instead, as a VPN does.

1. Turn on **Anti-cheat mode** in the settings (the gear at the top). Don't do it during a
   match: connections that LanControl moved are cut.
2. Choose the connection for your game after **Everything uses**.
3. **Restart the PC.** The driver stays loaded until then. Choose *Restart*, not
   *Shut down*, as that can keep it loaded.

The pill must say **Anti-cheat mode** before you play. If it says **Restart
needed** after a restart too, another program loaded the same driver.

Your rules work differently in this mode:

- Games and calls always use the connection you chose, whatever their rule says.
- Rules move downloads and web traffic, one server at a time. The first
  connection to a server still uses the chosen connection. LanControl reconnects
  Steam's downloads by itself; in other programs, pause and resume a download.
- A server that a program without that rule uses too stays on the chosen
  connection.
- **Combined** gives each server one of the connections.
- Programs without a rule use the chosen connection too. If that is your phone,
  their traffic counts as phone data.

LanControl can't promise that every anti-cheat accepts this. Try a game in its
menu or practice mode first.

Turn the mode off to get the exact rules back. Windows' own routing also comes
back then, and when you quit LanControl.

### Start with Windows

**Start with Windows**, in the settings (the gear at the top), starts LanControl, minimized to the tray, when you sign in.
It then starts with administrator rights and without asking. So if LanControl is
in a folder that other programs can change, such as Downloads, one of them could
replace it and get those rights too. LanControl warns you when you turn this on
outside Program Files, and again at each start. To fix it, quit LanControl, move
its folder to Program Files, start it there, and turn the option off and on
again.

### Keyboard

| Key | What it does |
|---|---|
| Ctrl+N | Opens **Add rule** |
| Tab, arrow keys | Move through the window |
| Enter or Space | Presses the button you are on |
| Delete | Asks whether to remove the rule whose buttons you are on |
| Esc | Closes the panel, or answers "Remove?" with No |

In the panel, Space ticks a connection and Enter saves, unless you are on
another button.

## Tray icon

Closing the window hides LanControl to the tray, and routing keeps running.

- **Blue and orange**: LanControl is routing.
- **Grey**: it is not: it is starting, there are no rules, all are paused, or it
  stepped aside after an error. Or Anti-cheat mode needs a restart. Point at the icon to see which.

Click the icon to open the window. Right-click it to **Show** the window or
**Quit**. Quitting stops all routing, and every program goes back to Windows'
normal behaviour.

## Notices

Notices appear at the top of the window, the newest first. A blue one is
information, and goes away after 10 seconds with the window open. Yellow
(warning) and red (error) ones stay until you close them with the cross. **×2**
means that it happened twice. The window keeps three at most: when there are
more, the least serious go first. The log has all of them.

The blue ones also appear as a Windows notification. So do the red ones while
the window is closed to the tray, once each until you open it. Notifications
never show IP addresses.

| Notice | Meaning |
|---|---|
| *program: connection unavailable, using default connection* or *program: its connection is missing…* | None of the rule's connections can be used now. A missing one is no longer on this PC. The program's new connections use Windows' default connection until one is back. |
| *connection back, program using it again* | The connection is back, and the rule applies again for new connections. |
| *connection unavailable, using Windows' default connection* | The default connection you chose is gone. It is used again when it is back. |
| *Couldn't change the default connection…* | The notice says why, for example a VPN. Windows' default connection is used. |
| *Couldn't start routing…* | Your rules don't apply. The notice says why, for example that the driver files are missing. Fix that and restart LanControl. |
| *Routing stopped after an internal error…* or *…repeated internal errors…* | LanControl found a problem in its own packet handling and stepped aside, so your internet keeps working. Restart LanControl to use your rules again. Saving a changed rule also tries again, but not after three failures in a short time. Details are in the log. |
| *Couldn't update routing for a changed connection…* | After a connection changed, LanControl couldn't update its packet filters. Programs with a rule may fail to connect until it succeeds. LanControl keeps retrying; programs without a rule are not affected. If it persists, quit and restart LanControl. |
| *Routing updated for the changed connections* | The update that failed before has worked. |
| *Settings file was invalid…* or *Could not read the settings file…* | LanControl started with no rules. Your old `config.toml` was copied to `config.toml.bad-<time>`. If that wasn't possible, it is copied before your next change is saved, and nothing is saved until that works or the file is gone. |
| *LanControl will start elevated at logon from…* | See [Start with Windows](#start-with-windows). |

## Safety

LanControl is built so that a problem in LanControl never takes your internet
down:

- If any part of its packet handling stops, crashes or is stuck for more than
  about a second, LanControl stops intercepting traffic. Everything then flows
  normally, without rules, and you get a notice.
- Quitting LanControl, or a crash, has the same effect: all traffic goes back to
  normal. Closing the window does not quit; see [Tray icon](#tray-icon).
- In [Anti-cheat mode](#anti-cheat-mode), quitting does the same. After a crash
  everything stays on the connection you chose until you start LanControl again or
  restart the PC.

## Limits

- **No true bonding.** A single download stream can't go faster than the one
  connection it is on. Combined helps programs that open many streams at once.
- **Per program only.** LanControl can't route by website, port or user.
- **IPv6** is rerouted when the target connection has a global IPv6 address.
  Otherwise that program's IPv6 traffic uses the default connection.
- **Steam caches.** Some internet providers have their own server for Steam's
  downloads, which other connections can't reach. While a rule sends Steam over
  another connection than Windows' default, LanControl hides that server from
  Steam, which then uses its public ones. This is not done in Anti-cheat mode,
  or if Windows looks up names with encrypted DNS. A cache in your own network
  is left alone.
- Very short connections may wait up to 15 ms the first time, while LanControl
  decides where they go.

## Updates

Once a day, LanControl asks GitHub whether a newer version is out; nothing about
you is sent. When there is one, it says so once, and the gear at the top gets a
dot. Click the gear and then **Download** to open the download page. To update, quit LanControl from the tray and replace the files in its
folder; your rules and settings stay.

To turn this off, click the gear and untick **Check for updates**.

## Files

| What | Where |
|---|---|
| Settings (rules, autostart) | `%APPDATA%\LanControl\config.toml` |
| Routes made in Anti-cheat mode, to clean up after a crash | `%APPDATA%\LanControl\routes.txt` |
| Phone data used this month, also by each program | `%APPDATA%\LanControl\usage.toml` |
| Log (for troubleshooting) | `%APPDATA%\LanControl\lancontrol.log` (kept under about 5 MB; the previous one is `lancontrol.log.1`) |
| Autostart | Windows Task Scheduler task named `LanControl` |

## Uninstalling

1. Turn off **Start with Windows**, or run `schtasks /Delete /TN LanControl /F` as
   administrator.
2. Quit LanControl from the tray.
3. Delete the LanControl folder and `%APPDATA%\LanControl`.

The WinDivert driver unloads by itself at the next restart.

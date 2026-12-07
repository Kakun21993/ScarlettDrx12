# Mouse and keyboard in the port source and Darner

Source comparison for ROADMAP task F3. Darner baseline `33ff92cc`. The
follow-ups below use Darner's existing input paths and the files reserved by
F4a–F4c.

## GameInput (F4a)

- **Short digital taps.** The port source latches rising edges of sampled KB/M buttons
  and digital triggers per pad slot for up to 100 ms. A successful current
  read acknowledges that slot's published bits. The next poll can then
  publish the released state. Losing capture or the slot clears the latch.
  Darner's current read takes the newest history entry, so it can already be
  neutral when a press and release both landed between title reads. Its
  next/previous reading APIs still retain their existing purpose. Port the
  latch and its tests for a 16 ms press at 30 FPS, independent slots, expiry
  and capture loss. [The port source latch](../reference/port-source/crates/*-hle/src/modules/gameinput/taps.rs#L18) ·
  [The port source poll](../reference/port-source/crates/*-hle/src/modules/gameinput.rs#L818) ·
  [The port source read acknowledgement](../reference/port-source/crates/*-hle/src/modules/gameinput.rs#L987) ·
  [Darner current read](../crates/darner-hle/src/modules/gameinput.rs#L1456)

- **Mouse-controlled right stick in native camera mode.** The port source uses the stick
  when its optional direct camera has not been called recently and offers a
  hold binding (Alt by default) that selects the stick even if the camera is
  live. Darner's native overlay takes right-stick motion from its radial-wheel
  path. Its direct camera and non-native aiming paths already exist. Review
  the idle fallback in [#525](https://git.gtahub.st/TrustNo1/Darner/pulls/525) alongside
  the distinct held-stick approach in [#429](https://git.gtahub.st/TrustNo1/Darner/pulls/429)
  before adding a second reader of the mouse deltas. Check the transition
  between camera look, the held action, the radial wheel and focus loss.
  [The port source camera activity](../reference/port-source/crates/*-hle/src/mousehook.rs#L153) ·
  [The port source stick hold](../reference/port-source/crates/*-hle/src/modules/gameinput/mouse.rs#L1656) ·
  [Darner overlay](../crates/darner-hle/src/modules/gameinput.rs#L4105)

## Camera and map hooks (F4b)

- **Vehicle camera delay.** The port source's `Auto` mode restarts a 1.5-second hold on
  mouse motion and hands control back to the title's recentering after it
  expires. Darner has an on/off bypass through F1 and F8. A port can extend
  that existing hook with a third mode. Check movement, repeated movement
  inside the hold, expiry and a physical pad. Driving bindings are F5a.
  [The port source modes](../reference/port-source/crates/*-hle/src/modules/gameinput/mouse.rs#L71) ·
  [The port source timer](../reference/port-source/crates/*-hle/src/vehicle.rs#L96) ·
  [Darner switch](../crates/darner-hle/src/mousehook.rs#L177) ·
  [Darner bypass](../crates/darner-hle/src/mousehook.rs#L342)

- **Map parity and the virtual HUD.** Both handle mouse cursor placement,
  map clicks, world-space dragging with a fallback and zoom at the cursor.
  The port source credits Darner for those hooks and adds a hit-test coordinate
  conversion when its experimental virtual HUD is active. The conversion
  moves the hover query from the centred 16:9 stage into output coordinates
  while retaining the stored cursor position. Revisit this with a Darner HUD
  mode that exposes separate stage and output dimensions. The port source also offers
  map-only wheel inversion. Darner currently uses the general wheel setting
  for that input in `gameinput.rs`, which is outside F4b's file list.
  [The port source map overview](../reference/port-source/crates/*-hle/src/mapmouse.rs#L5) ·
  [The port source hover conversion](../reference/port-source/crates/*-hle/src/mapmouse.rs#L155) ·
  [The port source opt-in](../reference/port-source/crates/*-hle/src/mapmouse.rs#L932) ·
  [Darner map hook](../crates/darner-hle/src/mousehook.rs#L694) ·
  [Darner wheel input](../crates/darner-hle/src/modules/gameinput.rs#L3394)

## Bindings and emulated stick (F4c)

- **Native-path bindings.** The port source sends its sampled side buttons, wheel and
  configured trigger mappings through one `mnk_pad` path. Darner uses
  `bindings.ini` in its legacy sampler and a separate native mouse overlay.
  Check [#402](https://git.gtahub.st/TrustNo1/Darner/pulls/402) for native sensitivity,
  [#405](https://git.gtahub.st/TrustNo1/Darner/pulls/405) for native side-button and
  wheel bindings, and [#584](https://git.gtahub.st/TrustNo1/Darner/pulls/584) for
  chords and scope zoom. Recheck the remaining bindings after those reviews.
  [The port source mapper](../reference/port-source/crates/*-hle/src/modules/gameinput/mouse.rs#L1633) ·
  [Darner legacy sampler](../crates/darner-hle/src/modules/mnk.rs#L456) ·
  [Darner native button mapping](../crates/darner-hle/src/modules/gameinput.rs#L2985)

- **Raw counts for the emulated stick.** The port source feeds captured Raw Input deltas
  to a radial velocity filter. Darner's legacy `mnk` sampler also uses a
  radial velocity filter, fed by cursor motion relative to the window
  centre. The useful comparison is the motion source at different poll
  rates, before changing the filter. Both paths should keep diagonal
  direction and settle to neutral after motion stops.
  [The port source raw-count consumer](../reference/port-source/crates/*-hle/src/modules/gameinput/mouse.rs#L1734) ·
  [Darner cursor sampling](../crates/darner-hle/src/modules/mnk.rs#L378) ·
  [Darner velocity filter](../crates/darner-hle/src/modules/mnk.rs#L422)

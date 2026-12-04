# PlayStation button prompts

The Xbox build of the title has Xbox button pictures only. With
`DARNER_PROMPTS=playstation` its prompts show a PlayStation pad's buttons
instead, drawn in the colours of the title's own pictures.

| Xbox | Shown as |
|---|---|
| A, B, X, Y | cross, circle, square, triangle, in the title's disc |
| LB, RB | L1, R1 on a near-square tag |
| LT, RT | L2, R2 on a near-square tag (a hold ring the title draws stays) |
| left and right stick clicks | L3, R3 in a plain disc |
| View | the touchpad, a silhouette with no disc |
| Menu | the Options button: a small pill under three short lines, no disc |
| D-pad | four separate arrows, the pressed ones white, the others grey |
| sticks' directions | unchanged |

## Turning it on

The prompts follow the F1 settings, read once at start (SAVE AND RESTART
NOW applies a change):

| Setting | Prompts |
|---|---|
| CONTROLS KEYBOARD, or MOUSE AND KEYBOARD on | keyboard key caps |
| CONTROLS DUALSENSE (NATIVE) | PlayStation buttons |
| anything else (AUTO, GAMEPAD) | PlayStation buttons when a PlayStation pad is connected at the start, the title's Xbox pictures otherwise |

The keyboard settings are asked first, so MOUSE AND KEYBOARD on gives key
caps whatever CONTROLS says. A DualSense, DualSense Edge or DualShock 4
connected at the start is found in Windows' list of HID devices by its
vendor and product id (nothing is opened; Sony headphones are not taken for
a pad), with or without an Xbox pad beside it. The title reads its icon
movie once, so a pad connected later changes the prompts at the next start.
`DARNER_DUALSENSE=0` reads no PlayStation pad, so finds none either.

`DARNER_PROMPTS=playstation` gives the PlayStation buttons with any other
CONTROLS setting and no pad found, for a PlayStation pad read through a
remapper that hides it: `darner play --set DARNER_PROMPTS=playstation`, or
`setx DARNER_PROMPTS playstation` in a command prompt, then a new window
(`darner play` keeps `DARNER_PROMPTS` when it clears the other switches).
`DARNER_PROMPTS=xbox` keeps the title's Xbox pictures whatever is connected,
and with CONTROLS KEYBOARD or MOUSE AND KEYBOARD on too, where the keys still
work (CONTROLS DUALSENSE still gives PlayStation buttons). `DARNER_PROMPTS=auto`
is the default: it used to be needed to look for a pad at all.

## How it works

It is the key caps' mechanism (`crates/darner-game/src/prompts`), with
other shapes drawn. When the title's streaming store hands over its icon
movie (a Scaleform movie of vector shapes), the hook keeps a redrawn copy in
memory and answers the title's later requests for that movie with it.
Darner reads and writes no file for it, the title's files stay as they
are, and no image ships with Darner. Everything is drawn in code from
lines and arcs, into the shapes each icon already has: the hook can redraw
a shape, give it a colour and empty it, but not add one.

- A, B, X and Y keep their disc. The letter becomes the symbol, in the
  letter's colour, as an outline sized against the disc (found from the
  letter's height, 46% of it):

  | Symbol | Width | Stroke |
  |---|---|---|
  | circle | 71.5% | 10.5% |
  | triangle | 75.5% (0.9 of that tall) | 12% |
  | square | 62% | 10% |
  | cross | 63% | 12% (the bars, with flat ends) |

  The triangle is raised 11% of its height so that it looks centred.
- A trigger becomes a near-square tag, 1.2 times as wide as it is tall,
  kept inside the frame. L2 and R2 are set on it in Segoe UI Bold (the
  host's font, as the key caps are), in the colour of the title's
  letters, as tall as the title's own lettering. Its two letters are two
  shapes, so each gets one character. The title draws a trigger as a
  black outline (the back shape), a white body and black letters: the
  back shape becomes the tag and the body the tag drawn in by 9% of its
  height, so the tag is white with a thin black edge, as the other
  buttons are white discs. Whichever of the two colours the letters stand
  out on fills it (filled with the outline's black, the tag was a black
  box with black letters, in photo mode and on hold prompts). A trigger
  with no body is the back shape alone, in a colour the letters stand out
  on. Any other shapes go. A hold ring the title draws around some of
  these prompts is not part of the icon, and stays. A bumper's tag
  reading L1 or R1 is half as large again, as tall as a capital letter of
  the title's text beside it, outlined the same way when the icon has a
  shape between its frame and its letters.
- A stick click's frame becomes a plain disc in the frame's colour,
  around the middle of the icon's cell and as large as the disc of the
  sticks' own icons (the L and R), with L3 or R3
  on it in the same font, 71% of the disc wide and 46% tall, in the
  letters' colour. The shapes between (the click's arrow tabs) go; a
  hold ring the title draws around some of these prompts is not part of
  the icon, and stays.
- View's back shape becomes the touchpad in the frame's colour: 1.2
  frames wide at the top, one at the bottom, half a frame tall, the bottom
  edge bowing down a little. View's lines become an outline around it in
  their own colour, 6% of the frame wide (a dark touchpad alone read as a
  black box on a dark scene); the shapes between go.
- Menu's disc and lines go, and its back shape becomes the Options button
  in the frame's colour, about a capital letter of the title's text tall:
  three lines 48% of the frame wide over a pill 32% wide and 54% tall.
- The D-pad's shapes become four arrows pointing at the middle of the
  icon's cell, each 28% of the cell wide and 40% long, together filling
  the old D-pad's room. The pressed ones are solid white, the others solid
  mid-grey.
- An icon that does not look as expected (a letter that is not one solid
  colour, a shape drawn elsewhere too) keeps its Xbox picture.

Known differences from a PlayStation pad's own prompts:

- The original icons have a thin dark outline around their shapes. The
  hook redraws the shapes an icon already has and cannot add one, so that
  outline is not drawn; the triggers, bumpers and touchpad get a light one
  from a shape they no longer need instead.
- The picture of an Xbox pad on the controls page in Settings stays: it
  would need an image rather than shapes drawn in code.
- The sticks' direction icons (a disc with L or R) keep their pictures.
- The title's animated hold prompts are not in the icon movie and keep
  their own pictures, as they do with the key caps.

The log says `prompts: PlayStation symbols drawn into the icon movie` once
the copy is made; the start prints `prompts        PlayStation symbols:
hook placed`.

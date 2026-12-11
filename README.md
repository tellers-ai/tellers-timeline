# Tellers Timeline

An open-source video timeline editing library for **Python and Rust**, built around **OpenTimelineIO (OTIO)**. Assemble a rough cut from timestamps, split linked picture and sound in one call, and hand the editable `.otio` file to the next tool. The timeline holds your cuts and media references. Your application handles playback and rendering.

[![Python package on PyPI](https://img.shields.io/pypi/v/tellers-timeline?label=PyPI&color=376c5d)](https://pypi.org/project/tellers-timeline/) [![Rust crate on crates.io](https://img.shields.io/crates/v/tellers-timeline-core?label=crates.io&color=915737)](https://crates.io/crates/tellers-timeline-core) [![CI status](https://github.com/tellers-ai/tellers-timeline/actions/workflows/ci.yml/badge.svg)](https://github.com/tellers-ai/tellers-timeline/actions/workflows/ci.yml)

[Python quickstart](#make-your-first-edit) · [Rust example](#read-a-timeline-in-rust) · [Insertion policies](#clip-insertion-policies) · [Visual debugger](#try-the-visual-debugger) · [Format reference](docs/otio-reference.md)

![An eight-second interview and its microphone track split together at three seconds, leaving two linked pairs.](docs/assets/linked-cut.gif)

## Install

**Python 3.8+**

```sh
python -m pip install tellers-timeline
```

**Rust** · Run this inside a Cargo project.

```sh
cargo add tellers-timeline-core
```

## Make your first edit

Save this as `first_edit.py` and run `python first_edit.py` to cut an eight-second interview at the three-second mark. You can try it without footage. The `.mov` and `.wav` paths are references that a player would open later.

```python
from pathlib import Path

from tellers_timeline import Clip, MediaReference, Stack, Timeline, Track


def source(filename, clip_id):
    media = MediaReference(f"file:///media/{filename}")
    return Clip(8.0, {"DEFAULT_MEDIA": media}, id=clip_id)


stack = Stack([Track(kind="video", id="V1")])
camera = source("interview.mov", "camera")
mic = source("interview.wav", "mic")
stack.insert_item_at_index("V1", 0, camera, "push", linked_audio_clips=[mic])
stack.split_item_at_time("camera", 3.0)

Path("interview.otio").write_text(Timeline(stack).to_json(), encoding="utf-8")
```

Open `interview.otio` in a text editor. Each track now contains a three-second clip followed by a five-second clip. The two halves of the interview still point to the same source files. To reopen the edit in Python, pass the file contents to `Timeline.parse_json()`.

## Read a timeline in Rust

To inspect the edit from Rust, create a small project next to `interview.otio`.

```sh
cargo new inspect-cut
cd inspect-cut
cargo add tellers-timeline-core serde_json
```

Put this in `src/main.rs`. It reads each track and prints its length.

```rust
use std::{env, error::Error, fs};
use tellers_timeline_core::Timeline;

fn main() -> Result<(), Box<dyn Error>> {
    let path = env::args().nth(1).ok_or("Pass a .otio file")?;
    let timeline: Timeline = serde_json::from_str(&fs::read_to_string(path)?)?;

    for track in &timeline.tracks.children {
        println!(
            "{:?}: {} items, {:.1}s",
            track.kind,
            track.items.len(),
            track.total_duration()
        );
    }
    Ok(())
}
```

```console
$ cargo run --quiet -- ../interview.otio
Audio: 2 items, 8.0s
Video: 2 items, 8.0s
```

## What works today

The examples above use the published packages. The table covers the current `main` branch.

| Editing task | What the engine does |
| --- | --- |
| Assemble a rough cut | Insert, move, trim, split, or delete clips. Push later material to make room, or overwrite just the overlapping range. |
| Keep dialogue in sync | Link a camera clip to one or more audio tracks. Splits and trims propagate to its sync partners. |
| Describe a finished edit | Store markers, transitions, nested compositions, text, transforms, and color grading as timeline data. |
| Clean up an import | `sanitize()` repairs missing or duplicate track and item IDs, merges adjacent gaps, and clamps clips to available media. Nothing moves in time: a clip it shortens leaves the rest as a gap, and a clip it drops takes its sync partners with it, each leaving a gap. |
| Protect approved material | `TimelineEditor` checks a batch of edits against named clip, track, or time-range locks before committing it. |

### Clip insertion policies

Drop two seconds of B-roll at **5 s**, inside an interview that runs from 2 to 6 s. The placement policy decides where the B-roll starts. The overlap policy decides what happens to the footage already there.

![A two-second B-roll clip lands at 2, 6, or 5 seconds depending on the placement policy. Each placement shows push extending the track to 10 seconds and override replacing footage within the original 8 seconds.](docs/assets/insertion-policies.gif)

| Placement policy | Where the B-roll starts | In this edit |
| --- | --- | --- |
| `insert_before` | Start of the interview | 2 s |
| `insert_after` | End of the interview | 6 s |
| `insert_before_or_after` | Nearest edge, with ties going to the start | 6 s |
| `split_and_insert` | At the drop point, splitting the clip or gap there | 5 s |

With `split_and_insert`, **`push`** moves the interview’s last second and the outro two seconds later. **`override`** replaces the interview’s last second and the outro’s first second. Pass both choices to `Stack.insert_item_at_time_by_id()` using `overlap_policy` and `insert_policy`. [Placement and overlap guide](DEVELOPMENT.md#placement-and-overlaps)

### Protect an approved ending

Suppose the end card is approved to start at **6 seconds**. Deleting a two-second slate would normally pull everything earlier. With an edit lock starting at 6 seconds, the default `reject` mode blocks that change. In `split_at_boundary` mode the interview moves earlier, a two-second gap opens before the end card, and the card still lands on cue.

![A ripple delete is first rejected, then allowed up to a lock. The interview moves to zero, a gap fills seconds four to six, and the end card stays at six seconds.](docs/assets/protected-ending.gif)

Build from `main` to try the guarded editor. [Source setup](DEVELOPMENT.md#local-setup) · [Edit policies and Python example](docs/edit-locks.md)

## Try the visual debugger

With Python 3 and a Rust toolchain installed, launch the sample timeline from a Bash shell.

```sh
git clone https://github.com/tellers-ai/tellers-timeline.git
cd tellers-timeline
tools/timeline-ui/run.sh --sample
```

Split a clip, then open the **Result** tab for the API call or the **JSON** tab for the serialized timeline. [Open the local debugger](http://127.0.0.1:8765/) · [Debugger guide](DEVELOPMENT.md#visual-test-ui)

## OTIO compatibility

Editing calls use seconds. In an `.otio` document, `RationalTime` stores a value and a rate, so 72 frames at 24 fps is 3 seconds. Clips use a source range to choose which part of the media plays. Their order on the track, including any gaps, determines when they play. [Worked example](docs/reading-otio.md#a-worked-example)

The library supports a subset of OTIO. Unknown object types and fields outside metadata can be lost on a round trip. AAF, EDL, and FCPXML workflows need a compatible external OTIO adapter. [Format reference](docs/otio-reference.md) · [Example documents](spec/examples) · [JSON Schema](spec/otio.schema.json)

### Building a shared language for editing

Tellers stores stable IDs and effect parameters in the `tellers.ai` namespace. If your editor represents an effect or a group of clips differently, a small timeline that shows what needs to survive the exchange makes a good interoperability fixture. [Contributing](CONTRIBUTING.md)

[Rust API](https://docs.rs/tellers-timeline-core) · [Python API signatures](bindings/python/python/tellers_timeline/__init__.pyi) · [Tellers](https://tellers.ai)

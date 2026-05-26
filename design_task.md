I want to build a control plane for the multiple instances of AI running on this computer. I'm solely using Claude right now, so the design can be slightly skewed towards Claude sheaninagans, but should work with any terminal-based AI.

I am a principal software enginner and highly value writing maintenable code, well tested code, the DRY principle, and core algorithms having a single source of truth.

I want this control plane to be terminal-based, as it will simplify integration with the AIs, which we assume are also terminal-based. I want the design to be inspired by lazygit: terminal-based, keyboard-focus (shortcuts inspired from vim or kitty).

The UI should be as follows:

To the left, the list of locations where AIs are running (or ran in the past), in the middle, the terminal of the AI currently being focused (that's where the user is going to input prompts, as if he was running this AI in isolation (e.g. claude on the command line)). Tab switches between panels. A bell unicode emoji should indicate AIs waiting for an answer from the user.

First we need to decide which programming language to use. Think that we need good libraries for interacting with terminals and displaying things in terminal. I have an inclination towards statically typed programming language but I'm open to suggestions.

Some of the AIs will be running on the host directly. Some others will run in docker compose containers. We need communication with a given AI to be abstracted away in a protocol, so that we can add other means of communications later on.

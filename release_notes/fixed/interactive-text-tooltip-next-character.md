gpui: Update a visible `InteractiveText` tooltip when the text moves under a still pointer.
Without an `on_hover` listener, it kept describing the character that was there before.

gpui_platform_windows: Keep a window blocked while any of its
`WindowKind::Dialog` windows is open, instead of accepting input again as soon
as the first of them closes.

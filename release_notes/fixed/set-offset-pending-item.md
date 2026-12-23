gpui: Let `ScrollHandle::set_offset` replace an earlier `scroll_to_item` or
`scroll_to_top_of_item` that has not been applied yet. The list jumped to the item instead of
the offset set last.

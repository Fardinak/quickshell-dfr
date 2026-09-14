#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum VisibleContent {
    Remote,
    Media,
    Function,
}

pub fn visible_content(
    remote_active: bool,
    fn_pressed: bool,
    function_row_default: bool,
) -> VisibleContent {
    if fn_pressed ^ function_row_default {
        VisibleContent::Function
    } else if remote_active {
        VisibleContent::Remote
    } else {
        VisibleContent::Media
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn function_row_default_toggles_function_and_media_priority_slots() {
        assert_eq!(visible_content(false, false, false), VisibleContent::Media);
        assert_eq!(
            visible_content(false, true, false),
            VisibleContent::Function
        );
        assert_eq!(
            visible_content(false, false, true),
            VisibleContent::Function
        );
        assert_eq!(visible_content(false, true, true), VisibleContent::Media);

        assert_eq!(visible_content(true, false, false), VisibleContent::Remote);
        assert_eq!(visible_content(true, true, false), VisibleContent::Function);
        assert_eq!(visible_content(true, false, true), VisibleContent::Function);
        assert_eq!(visible_content(true, true, true), VisibleContent::Remote);
    }
}

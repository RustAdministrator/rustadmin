/// How long after the user's own touch on the remote screen a report that a text field has
/// the focus still opens the keyboard. The host looks at the focus every 300 ms and reports
/// the result of a click 250 ms after it; the rest is the round trip. A report without a
/// touch shortly before it (a program that moved the focus by itself) opens nothing.
const kRemoteTextFieldKeyboardWindow = Duration(milliseconds: 2000);

/// Whether the session opens the soft keyboard for a report of the host's focus.
bool shouldOpenKeyboardForRemoteTextField({
  required bool enabled,
  required bool editable,
  required bool keyboardVisible,
  required bool canType,
  required Duration? sinceLastTouch,
}) =>
    enabled &&
    editable &&
    !keyboardVisible &&
    canType &&
    sinceLastTouch != null &&
    !sinceLastTouch.isNegative &&
    sinceLastTouch <= kRemoteTextFieldKeyboardWindow;

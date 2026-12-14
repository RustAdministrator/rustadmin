import 'package:flutter_hbb/mobile/remote_text_field_keyboard.dart';
import 'package:flutter_hbb/models/session_event.dart';
import 'package:flutter_test/flutter_test.dart';

void main() {
  bool open({
    bool enabled = true,
    bool editable = true,
    bool keyboardVisible = false,
    bool canType = true,
    Duration? sinceLastTouch = const Duration(milliseconds: 600),
  }) => shouldOpenKeyboardForRemoteTextField(
    enabled: enabled,
    editable: editable,
    keyboardVisible: keyboardVisible,
    canType: canType,
    sinceLastTouch: sinceLastTouch,
  );

  test('a text field the user has just touched opens the keyboard', () {
    expect(open(), isTrue);
    expect(open(sinceLastTouch: kRemoteTextFieldKeyboardWindow), isTrue);
  });

  test('nothing opens it otherwise', () {
    // The option is off by default.
    expect(open(enabled: false), isFalse);
    // The focus is not in a text field.
    expect(open(editable: false), isFalse);
    // It is open already.
    expect(open(keyboardVisible: true), isFalse);
    // View only, or no keyboard permission.
    expect(open(canType: false), isFalse);
    // A program moved the focus by itself: no touch, or not shortly before.
    expect(open(sinceLastTouch: null), isFalse);
    expect(
      open(
        sinceLastTouch:
            kRemoteTextFieldKeyboardWindow + const Duration(milliseconds: 1),
      ),
      isFalse,
    );
    expect(open(sinceLastTouch: const Duration(milliseconds: -1)), isFalse);
  });

  test('the host report is read from the session event', () {
    for (final (value, editable) in [('true', true), ('false', false)]) {
      final event = decodeTypedSessionEvent({
        'name': 'text_input_focus',
        'editable': value,
      });
      expect(event, isA<TextInputFocusSessionEvent>());
      expect((event as TextInputFocusSessionEvent).editable, editable);
    }
    expect(
      decodeTypedSessionEvent({'name': 'text_input_focus', 'editable': 'x'}),
      isA<InvalidSessionEvent>(),
    );
  });
}

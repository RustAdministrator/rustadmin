package io.github.rustadministrator.rustadmin

import android.app.Activity
import android.content.Context
import android.graphics.Color
import android.os.Build
import android.text.InputType
import android.view.Gravity
import android.view.KeyEvent
import android.view.View
import android.view.ViewGroup
import android.view.WindowManager
import android.view.inputmethod.BaseInputConnection
import android.view.inputmethod.EditorInfo
import android.view.inputmethod.InputMethodManager
import android.widget.FrameLayout
import java.util.Locale

internal sealed interface RemoteKeyboardEvent {
    data class PhysicalKey(
        val usbHidUsage: Int,
        val down: Boolean,
        val repeat: Boolean = false,
        val lockModes: Int = 0,
        val modifierUsages: List<Int> = emptyList(),
        val origin: AndroidKeyboardOrigin = AndroidKeyboardOrigin.UNKNOWN,
        val textCandidate: String? = null,
        val deadKeyAccent: Int? = null,
    ) : RemoteKeyboardEvent
    data class PhysicalPressBatch(
        val usbHidUsage: Int,
        val count: Int,
        val lockModes: Int = 0,
        val modifierUsages: List<Int> = emptyList(),
        val origin: AndroidKeyboardOrigin = AndroidKeyboardOrigin.UNKNOWN,
        val textCandidate: String? = null,
        val deadKeyAccent: Int? = null,
    ) : RemoteKeyboardEvent
    data class Rejected(val reason: AndroidInputRejection) : RemoteKeyboardEvent
    data class CommittedText(
        val text: String,
        val origin: AndroidKeyboardOrigin = AndroidKeyboardOrigin.UNKNOWN,
    ) : RemoteKeyboardEvent
}

internal data class AndroidInputLayoutInfo(
    val languageTag: String,
    val layoutType: String,
)

internal object AndroidInputLayoutMetadata {
    private const val MAX_CHARS = 64

    fun canonicalizeLanguageTag(rawTag: String): String =
        Locale.forLanguageTag(rawTag.replace('_', '-')).toLanguageTag()
            .takeUnless { it == "und" }
            .orEmpty()
            .take(MAX_CHARS)

    fun sanitizeLayoutType(rawLayout: String): String = rawLayout
        .filter { it.isLetterOrDigit() || it in "-_+." }
        .take(MAX_CHARS)
}

internal object AndroidCommittedTextBounds {
    const val MAX_UTF8_BYTES = 64 * 1024

    fun validate(value: String): AndroidInputRejection? {
        var index = 0
        var bytes = 0
        while (index < value.length) {
            val unit = value[index]
            if (Character.isHighSurrogate(unit)) {
                if (index + 1 >= value.length || !Character.isLowSurrogate(value[index + 1])) {
                    return AndroidInputRejection.INVALID_TEXT
                }
                bytes += 4
                index += 2
            } else if (Character.isLowSurrogate(unit)) {
                return AndroidInputRejection.INVALID_TEXT
            } else {
                bytes += if (unit.code <= 0x7f) 1 else if (unit.code <= 0x7ff) 2 else 3
                index++
            }
            if (bytes > MAX_UTF8_BYTES) return AndroidInputRejection.TEXT_SIZE
        }
        return null
    }
}

internal object AndroidKeyToUsbHid {
    fun map(keyCode: Int, hardwareScanCode: Int = 0): Int? = when (keyCode) {
        in KeyEvent.KEYCODE_A..KeyEvent.KEYCODE_Z ->
            0x04 + keyCode - KeyEvent.KEYCODE_A

        in KeyEvent.KEYCODE_1..KeyEvent.KEYCODE_9 ->
            0x1e + keyCode - KeyEvent.KEYCODE_1

        KeyEvent.KEYCODE_0 -> 0x27
        KeyEvent.KEYCODE_ENTER, KeyEvent.KEYCODE_DPAD_CENTER -> 0x28
        KeyEvent.KEYCODE_ESCAPE -> 0x29
        KeyEvent.KEYCODE_DEL -> 0x2a
        KeyEvent.KEYCODE_TAB -> 0x2b
        KeyEvent.KEYCODE_SPACE -> 0x2c
        KeyEvent.KEYCODE_MINUS -> 0x2d
        KeyEvent.KEYCODE_EQUALS -> 0x2e
        KeyEvent.KEYCODE_LEFT_BRACKET -> 0x2f
        KeyEvent.KEYCODE_RIGHT_BRACKET -> 0x30
        KeyEvent.KEYCODE_BACKSLASH -> if (hardwareScanCode == 86) 0x64 else 0x31
        KeyEvent.KEYCODE_SEMICOLON -> 0x33
        KeyEvent.KEYCODE_APOSTROPHE -> 0x34
        KeyEvent.KEYCODE_GRAVE -> 0x35
        KeyEvent.KEYCODE_COMMA -> 0x36
        KeyEvent.KEYCODE_PERIOD -> 0x37
        KeyEvent.KEYCODE_SLASH -> 0x38
        KeyEvent.KEYCODE_CAPS_LOCK -> 0x39
        in KeyEvent.KEYCODE_F1..KeyEvent.KEYCODE_F12 ->
            0x3a + keyCode - KeyEvent.KEYCODE_F1

        KeyEvent.KEYCODE_SYSRQ -> 0x46
        KeyEvent.KEYCODE_SCROLL_LOCK -> 0x47
        KeyEvent.KEYCODE_BREAK -> 0x48
        KeyEvent.KEYCODE_INSERT -> 0x49
        KeyEvent.KEYCODE_MOVE_HOME -> 0x4a
        KeyEvent.KEYCODE_PAGE_UP -> 0x4b
        KeyEvent.KEYCODE_FORWARD_DEL -> 0x4c
        KeyEvent.KEYCODE_MOVE_END -> 0x4d
        KeyEvent.KEYCODE_PAGE_DOWN -> 0x4e
        KeyEvent.KEYCODE_DPAD_RIGHT -> 0x4f
        KeyEvent.KEYCODE_DPAD_LEFT -> 0x50
        KeyEvent.KEYCODE_DPAD_DOWN -> 0x51
        KeyEvent.KEYCODE_DPAD_UP -> 0x52
        KeyEvent.KEYCODE_NUM_LOCK -> 0x53
        KeyEvent.KEYCODE_NUMPAD_DIVIDE -> 0x54
        KeyEvent.KEYCODE_NUMPAD_MULTIPLY -> 0x55
        KeyEvent.KEYCODE_NUMPAD_SUBTRACT -> 0x56
        KeyEvent.KEYCODE_NUMPAD_ADD -> 0x57
        KeyEvent.KEYCODE_NUMPAD_ENTER -> 0x58
        in KeyEvent.KEYCODE_NUMPAD_1..KeyEvent.KEYCODE_NUMPAD_9 ->
            0x59 + keyCode - KeyEvent.KEYCODE_NUMPAD_1

        KeyEvent.KEYCODE_NUMPAD_0 -> 0x62
        KeyEvent.KEYCODE_NUMPAD_DOT -> 0x63
        KeyEvent.KEYCODE_MENU -> 0x65
        KeyEvent.KEYCODE_NUMPAD_EQUALS -> 0x67
        KeyEvent.KEYCODE_NUMPAD_COMMA -> if (hardwareScanCode == 95) 0x8c else 0x85
        KeyEvent.KEYCODE_RO -> 0x87
        KeyEvent.KEYCODE_KATAKANA_HIRAGANA -> 0x88
        KeyEvent.KEYCODE_YEN -> 0x89
        KeyEvent.KEYCODE_HENKAN -> 0x8a
        KeyEvent.KEYCODE_MUHENKAN -> 0x8b
        // Generic.kl maps Linux HANGEUL/HANJA to KANA/EISU.
        KeyEvent.KEYCODE_KANA -> 0x90
        KeyEvent.KEYCODE_EISU -> 0x91
        KeyEvent.KEYCODE_ZENKAKU_HANKAKU -> 0x94
        KeyEvent.KEYCODE_CTRL_LEFT -> 0xe0
        KeyEvent.KEYCODE_SHIFT_LEFT -> 0xe1
        KeyEvent.KEYCODE_ALT_LEFT -> 0xe2
        KeyEvent.KEYCODE_META_LEFT -> 0xe3
        KeyEvent.KEYCODE_CTRL_RIGHT -> 0xe4
        KeyEvent.KEYCODE_SHIFT_RIGHT -> 0xe5
        KeyEvent.KEYCODE_ALT_RIGHT -> 0xe6
        KeyEvent.KEYCODE_META_RIGHT -> 0xe7
        else -> null
    }
}

internal object AndroidMetaStateToUsbHid {
    fun bridgeLockModes(metaState: Int): Int {
        // Legacy bridge representation; Rust alone maps it to the V2 wire bits.
        var locks = 0
        if (metaState and KeyEvent.META_CAPS_LOCK_ON != 0) locks = locks or 2
        if (metaState and KeyEvent.META_NUM_LOCK_ON != 0) locks = locks or 4
        if (metaState and KeyEvent.META_SCROLL_LOCK_ON != 0) locks = locks or 8
        return locks
    }

    fun modifiers(metaState: Int): List<Int> = buildList {
        addModifierPair(
            metaState = metaState,
            genericMask = KeyEvent.META_CTRL_ON,
            leftMask = KeyEvent.META_CTRL_LEFT_ON,
            rightMask = KeyEvent.META_CTRL_RIGHT_ON,
            leftUsage = 0xe0,
            rightUsage = 0xe4,
        )
        addModifierPair(
            metaState = metaState,
            genericMask = KeyEvent.META_SHIFT_ON,
            leftMask = KeyEvent.META_SHIFT_LEFT_ON,
            rightMask = KeyEvent.META_SHIFT_RIGHT_ON,
            leftUsage = 0xe1,
            rightUsage = 0xe5,
        )
        addModifierPair(
            metaState = metaState,
            genericMask = KeyEvent.META_ALT_ON,
            leftMask = KeyEvent.META_ALT_LEFT_ON,
            rightMask = KeyEvent.META_ALT_RIGHT_ON,
            leftUsage = 0xe2,
            rightUsage = 0xe6,
        )
        addModifierPair(
            metaState = metaState,
            genericMask = KeyEvent.META_META_ON,
            leftMask = KeyEvent.META_META_LEFT_ON,
            rightMask = KeyEvent.META_META_RIGHT_ON,
            leftUsage = 0xe3,
            rightUsage = 0xe7,
        )
    }

    private fun MutableList<Int>.addModifierPair(
        metaState: Int,
        genericMask: Int,
        leftMask: Int,
        rightMask: Int,
        leftUsage: Int,
        rightUsage: Int,
    ) {
        val hasLeft = metaState and leftMask != 0
        val hasRight = metaState and rightMask != 0
        if (hasLeft) add(leftUsage)
        if (hasRight) add(rightUsage)
        if (!hasLeft && !hasRight && metaState and genericMask != 0) add(leftUsage)
    }
}

internal class AndroidPhysicalKeyRouter {
    fun route(
        action: Int,
        keyCode: Int,
        metaState: Int,
        repeatCount: Int = 0,
        origin: AndroidKeyboardOrigin = AndroidKeyboardOrigin.UNKNOWN,
        unicodeCodePoint: Int = 0,
        scanCode: Int = 0,
    ): List<RemoteKeyboardEvent>? {
        val usage = AndroidKeyToUsbHid.map(
            keyCode, if (origin == AndroidKeyboardOrigin.HARDWARE) scanCode else 0,
        ) ?: return unmappedCharacter(action, repeatCount, origin, unicodeCodePoint)
        val candidate = AndroidKeyboardProvenance.textCandidate(unicodeCodePoint)
        val accent = AndroidKeyboardProvenance.deadKeyAccent(unicodeCodePoint)
        val lockModes = AndroidMetaStateToUsbHid.bridgeLockModes(metaState)
        val modifiers =
            if (usage in 0xe0..0xe7) emptyList()
            else AndroidMetaStateToUsbHid.modifiers(metaState)
        return when (action) {
            KeyEvent.ACTION_DOWN -> listOf(
                RemoteKeyboardEvent.PhysicalKey(
                    usage,
                    true,
                    repeat = repeatCount > 0,
                    lockModes = lockModes,
                    modifierUsages = modifiers,
                    origin = origin,
                    textCandidate = candidate,
                    deadKeyAccent = accent,
                ),
            )
            KeyEvent.ACTION_UP -> listOf(
                RemoteKeyboardEvent.PhysicalKey(
                    usage,
                    false,
                    lockModes = lockModes,
                    modifierUsages = modifiers,
                    origin = origin,
                    textCandidate = candidate,
                    deadKeyAccent = accent,
                ),
            )
            KeyEvent.ACTION_MULTIPLE -> if (repeatCount in 1..MAX_SYNTHETIC_REPEAT_COUNT) {
                listOf(RemoteKeyboardEvent.PhysicalPressBatch(
                    usage, repeatCount, lockModes, modifiers, origin, candidate, accent,
                ))
            } else {
                listOf(RemoteKeyboardEvent.Rejected(AndroidInputRejection.PRESS_COUNT))
            }
            else -> null
        }
    }

    /**
     * A key without a USB HID identity that still produces a printable character goes as
     * committed text. Gboard sends '@', '#', '+' and '*' this way to a field that takes no
     * text (TYPE_NULL): KEYCODE_AT, KEYCODE_POUND, KEYCODE_PLUS, KEYCODE_STAR. Without this the
     * key was dropped. Its release is consumed; a key without a character returns null, so the
     * caller goes on as before.
     */
    private fun unmappedCharacter(
        action: Int,
        repeatCount: Int,
        origin: AndroidKeyboardOrigin,
        unicodeCodePoint: Int,
    ): List<RemoteKeyboardEvent>? {
        val text = AndroidKeyboardProvenance.textCandidate(unicodeCodePoint) ?: return null
        fun commit(value: String): RemoteKeyboardEvent =
            AndroidCommittedTextBounds.validate(value)?.let { RemoteKeyboardEvent.Rejected(it) }
                ?: RemoteKeyboardEvent.CommittedText(value, origin)
        return when (action) {
            KeyEvent.ACTION_DOWN -> listOf(commit(text))
            KeyEvent.ACTION_UP -> emptyList()
            KeyEvent.ACTION_MULTIPLE -> if (repeatCount in 1..MAX_SYNTHETIC_REPEAT_COUNT) {
                listOf(commit(text.repeat(repeatCount)))
            } else {
                listOf(RemoteKeyboardEvent.Rejected(AndroidInputRejection.PRESS_COUNT))
            }
            else -> null
        }
    }

    private companion object {
        const val MAX_SYNTHETIC_REPEAT_COUNT = 64
    }
}

internal class RemoteKeyboardInputView(
    context: Context,
    private val emit: (RemoteKeyboardEvent) -> Unit,
) : View(context) {
    private val physicalKeyRouter = AndroidPhysicalKeyRouter()
    private val fallbackConnection = object : BaseInputConnection(this, false) {
        override fun sendKeyEvent(event: KeyEvent): Boolean = routeKeyEvent(event, fromInputConnection = true)

        override fun deleteSurroundingText(beforeLength: Int, afterLength: Int): Boolean {
            repeat(beforeLength.coerceIn(0, MAX_SYNTHETIC_DELETE_COUNT)) {
                emitKeyClick(KeyEvent.KEYCODE_DEL)
            }
            repeat(afterLength.coerceIn(0, MAX_SYNTHETIC_DELETE_COUNT)) {
                emitKeyClick(KeyEvent.KEYCODE_FORWARD_DEL)
            }
            return true
        }

        override fun performEditorAction(actionCode: Int): Boolean {
            emitKeyClick(KeyEvent.KEYCODE_ENTER)
            return true
        }
    }

    init {
        setBackgroundColor(Color.TRANSPARENT)
        isFocusable = true
        isFocusableInTouchMode = true
    }

    override fun onCheckIsTextEditor(): Boolean = true

    override fun onCreateInputConnection(outAttrs: EditorInfo): BaseInputConnection {
        outAttrs.inputType = InputType.TYPE_NULL
        outAttrs.imeOptions =
            EditorInfo.IME_FLAG_NO_EXTRACT_UI or EditorInfo.IME_FLAG_NO_FULLSCREEN
        return fallbackConnection
    }

    override fun onKeyDown(keyCode: Int, event: KeyEvent): Boolean = routeKeyEvent(event)

    override fun onKeyUp(keyCode: Int, event: KeyEvent): Boolean = routeKeyEvent(event)

    @Suppress("DEPRECATION")
    override fun onKeyMultiple(keyCode: Int, count: Int, event: KeyEvent): Boolean = routeKeyEvent(event)

    @Suppress("DEPRECATION")
    private fun routeKeyEvent(event: KeyEvent, fromInputConnection: Boolean = false): Boolean {
        val device = event.device
        val origin = AndroidKeyboardProvenance.classify(
            fromInputConnection,
            event.flags,
            event.deviceId,
            event.source,
            device?.sources ?: 0,
            device?.isVirtual,
        )
        when (event.action) {
            KeyEvent.ACTION_DOWN, KeyEvent.ACTION_UP, KeyEvent.ACTION_MULTIPLE -> {
                val routed = physicalKeyRouter.route(
                    event.action,
                    event.keyCode,
                    event.metaState,
                    event.repeatCount,
                    origin,
                    event.unicodeChar,
                    event.scanCode,
                )
                if (routed != null) {
                    routed.forEach(emit)
                    return true
                }
            }
        }

        val text = event.characters
        if (!text.isNullOrEmpty()) {
            val rejection = AndroidCommittedTextBounds.validate(text)
            if (rejection == null) {
                emit(RemoteKeyboardEvent.CommittedText(text, origin))
            } else {
                emit(RemoteKeyboardEvent.Rejected(rejection))
            }
            return true
        }
        return false
    }

    private fun emitKeyClick(keyCode: Int) {
        val usage = AndroidKeyToUsbHid.map(keyCode) ?: return
        emit(RemoteKeyboardEvent.PhysicalPressBatch(usage, 1, origin = AndroidKeyboardOrigin.IME))
    }

    private companion object {
        const val MAX_SYNTHETIC_DELETE_COUNT = 64
    }
}

internal class RemoteKeyboardController(
    private val activity: Activity,
    private val emitToFlutter: (Map<String, Any?>) -> Unit,
) {
    private val diagnostics = AndroidInputDiagnostics()
    private var view: RemoteKeyboardInputView? = null
    private var sessionId = ""
    private var mode = "auto"
    private var physicalEvents = 0L
    private var syntheticModifierEvents = 0L
    private var textFallbacks = 0L

    fun show(sessionId: String, mode: String): Boolean {
        if (sessionId.isBlank()) return false
        if (this.sessionId == sessionId && view?.visibility == View.VISIBLE) {
            this.mode = mode
            return true
        }
        this.sessionId = sessionId
        this.mode = mode
        val inputView = view ?: createView().also { view = it }
        inputView.visibility = View.VISIBLE
        activity.window.clearFlags(WindowManager.LayoutParams.FLAG_ALT_FOCUSABLE_IM)
        inputView.requestFocus()
        inputView.post {
            val inputMethodManager =
                activity.getSystemService(Context.INPUT_METHOD_SERVICE) as InputMethodManager
            inputMethodManager.restartInput(inputView)
            inputMethodManager.showSoftInput(inputView, InputMethodManager.SHOW_IMPLICIT)
        }
        diagnostics.keyboardEnabled(mode)
        return true
    }

    fun hide(requestedSessionId: String? = null) {
        if (requestedSessionId != null && requestedSessionId != sessionId) return
        val inputView = view ?: return
        val inputMethodManager =
            activity.getSystemService(Context.INPUT_METHOD_SERVICE) as InputMethodManager
        inputMethodManager.hideSoftInputFromWindow(inputView.windowToken, 0)
        inputView.clearFocus()
        inputView.visibility = View.GONE
        if (sessionId.isNotEmpty()) {
            diagnostics.keyboardDisabled(mode, physicalEvents, syntheticModifierEvents, textFallbacks)
        }
        sessionId = ""
        physicalEvents = 0
        syntheticModifierEvents = 0
        textFallbacks = 0
    }

    fun destroy() {
        hide()
        view?.let { inputView ->
            (inputView.parent as? ViewGroup)?.removeView(inputView)
        }
        view = null
    }

    private fun createView(): RemoteKeyboardInputView {
        val inputView = RemoteKeyboardInputView(activity) { event ->
            val currentSessionId = sessionId
            if (currentSessionId.isNotEmpty()) {
                when (event) {
                    is RemoteKeyboardEvent.PhysicalKey -> {
                        physicalEvents += 1
                        syntheticModifierEvents += event.modifierUsages.size
                        val layout = if (event.origin == AndroidKeyboardOrigin.IME) currentInputLayout()
                            else AndroidInputLayoutInfo("", "")
                        emitToFlutter(
                            mapOf(
                                "session_id" to currentSessionId,
                                "kind" to "physical",
                                "usb_hid_usage" to event.usbHidUsage,
                                "down" to event.down,
                                "repeat" to event.repeat,
                                "lock_modes" to event.lockModes,
                                "modifier_usages" to event.modifierUsages,
                                "origin" to event.origin.wireName,
                                "text_candidate" to event.textCandidate.orEmpty(),
                                "dead_key_accent" to event.deadKeyAccent,
                                "source_language_tag" to layout.languageTag,
                                "source_layout_type" to layout.layoutType,
                            ),
                        )
                    }

                    is RemoteKeyboardEvent.CommittedText -> {
                        textFallbacks += 1
                        val layout = currentInputLayout()
                        emitToFlutter(
                            mapOf(
                                "session_id" to currentSessionId,
                                "kind" to "text",
                                "text" to event.text,
                                "origin" to event.origin.wireName,
                                "source_language_tag" to layout.languageTag,
                                "source_layout_type" to layout.layoutType,
                            ),
                        )
                    }
                    is RemoteKeyboardEvent.PhysicalPressBatch -> {
                        physicalEvents += event.count * 2L
                        syntheticModifierEvents += event.modifierUsages.size
                        val layout = if (event.origin == AndroidKeyboardOrigin.IME) currentInputLayout()
                            else AndroidInputLayoutInfo("", "")
                        emitToFlutter(mapOf(
                            "session_id" to currentSessionId,
                            "kind" to "press_batch",
                            "usb_hid_usage" to event.usbHidUsage,
                            "count" to event.count,
                            "lock_modes" to event.lockModes,
                            "modifier_usages" to event.modifierUsages,
                            "origin" to event.origin.wireName,
                            "text_candidate" to event.textCandidate.orEmpty(),
                            "dead_key_accent" to event.deadKeyAccent,
                            "source_language_tag" to layout.languageTag,
                            "source_layout_type" to layout.layoutType,
                        ))
                    }
                    is RemoteKeyboardEvent.Rejected -> {
                        diagnostics.rejected(event.reason)
                        emitToFlutter(mapOf(
                            "session_id" to currentSessionId,
                            "kind" to "rejected",
                            "reason" to event.reason.diagnosticName,
                        ))
                    }
                }
            }
        }
        val root = activity.findViewById<ViewGroup>(android.R.id.content)
        val layoutParams = FrameLayout.LayoutParams(1, 1, Gravity.TOP or Gravity.START)
        root.addView(inputView, layoutParams)
        return inputView
    }

    @Suppress("DEPRECATION")
    private fun currentInputLayout(): AndroidInputLayoutInfo {
        val inputMethodManager =
            activity.getSystemService(Context.INPUT_METHOD_SERVICE) as InputMethodManager
        val subtype = inputMethodManager.currentInputMethodSubtype
            ?: return AndroidInputLayoutInfo("", "")
        val hintedTag = if (Build.VERSION.SDK_INT >= Build.VERSION_CODES.UPSIDE_DOWN_CAKE) {
            subtype.physicalKeyboardHintLanguageTag?.toLanguageTag().orEmpty()
        } else {
            ""
        }
        val rawTag = hintedTag.ifEmpty {
            subtype.languageTag.ifEmpty { subtype.locale.replace('_', '-') }
        }
        val canonicalTag = AndroidInputLayoutMetadata.canonicalizeLanguageTag(rawTag)
        val hintedLayout = if (Build.VERSION.SDK_INT >= Build.VERSION_CODES.UPSIDE_DOWN_CAKE) {
            subtype.physicalKeyboardHintLayoutType
        } else {
            ""
        }
        val rawLayout = hintedLayout.ifEmpty {
            subtype.getExtraValueOf("KeyboardLayoutSet").orEmpty()
        }
        val layoutType = AndroidInputLayoutMetadata.sanitizeLayoutType(rawLayout)
        return AndroidInputLayoutInfo(canonicalTag, layoutType)
    }
}

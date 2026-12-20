import React, { useEffect, useRef } from 'react';
import {
  compositionIntent,
  inputIntent,
  namedKey,
  type InputIntent,
} from '../../lib/remoteDesktop/mobileKeys';

/**
 * What the field always holds. Android keyboards say nothing when Backspace is
 * pressed in an empty field.
 */
const FILL = '  ';

/**
 * A text field that nobody sees, for the soft keyboard to type into. What is
 * typed goes out at once and the field goes back to its filling.
 */
export const MobileKeyboard: React.FC<{
  open: boolean;
  onIntent: (intent: NonNullable<InputIntent>) => void;
  onClose: () => void;
}> = ({ open, onIntent, onClose }) => {
  const field = useRef<HTMLTextAreaElement>(null);

  useEffect(() => {
    if (open) field.current?.focus();
    else field.current?.blur();
  }, [open]);

  // Native: React's onBeforeInput is not the browser's event.
  useEffect(() => {
    const el = field.current;
    if (!el) return;
    const emit = (intent: InputIntent) => {
      if (intent) onIntent(intent);
    };
    const refill = () => {
      el.value = FILL;
      el.setSelectionRange(FILL.length, FILL.length);
    };
    // Android does not let every change be prevented, so it is undone as well.
    const changed = (e: Event) => {
      if (!(e instanceof InputEvent && e.isComposing)) refill();
    };
    refill();
    const typed = (e: InputEvent) => {
      e.preventDefault();
      emit(inputIntent(e));
    };
    const committed = (e: CompositionEvent) => {
      emit(compositionIntent(e.data));
      refill();
    };
    el.addEventListener('beforeinput', typed);
    el.addEventListener('input', changed);
    el.addEventListener('focus', refill);
    el.addEventListener('compositionend', committed);
    return () => {
      el.removeEventListener('beforeinput', typed);
      el.removeEventListener('input', changed);
      el.removeEventListener('focus', refill);
      el.removeEventListener('compositionend', committed);
    };
  }, [onIntent]);

  return (
    <textarea
      ref={field}
      className="mob-keyboard"
      aria-hidden="true"
      tabIndex={-1}
      autoCapitalize="off"
      autoCorrect="off"
      spellCheck={false}
      onBlur={onClose}
      onKeyDown={(e) => {
        // A hardware keyboard, or a soft one that sends real keys.
        const code = e.nativeEvent.isComposing ? null : namedKey(e.key);
        if (!code) return;
        e.preventDefault();
        onIntent({ kind: 'key', code });
      }}
    />
  );
};

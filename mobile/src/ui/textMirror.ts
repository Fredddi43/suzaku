// A native field can emit several edits between React commits. An acknowledgement
// of an earlier edit must not reset the caret, composition or newer characters.
export function createTextMirror() {
  const pending: string[] = [];
  return {
    edited(value: string) {
      pending.push(value);
    },
    committed(value: string, input: { readonly text: string; setText(value: string): void } | null) {
      const index = pending.lastIndexOf(value);
      if (index >= 0) {
        pending.splice(0, index + 1);
        return;
      }
      pending.length = 0;
      if (input && input.text !== value) input.setText(value);
    },
  };
}

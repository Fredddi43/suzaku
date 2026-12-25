import { useEffect } from "react";
import { useToast } from "../kit.tsx";
import { watchReadOnly } from "../readOnly.ts";

/** Says on every screen why an edit did nothing while Suzaku Desktop is in Read-Only Mode. */
export function ReadOnlyNotice() {
  const { toast, show } = useToast();
  useEffect(() => watchReadOnly(show), [show]);
  return toast;
}

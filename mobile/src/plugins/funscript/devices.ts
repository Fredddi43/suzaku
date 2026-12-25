import type { Script, Tuning } from "./script.ts";

/** A readable failure from a device or its service. The message never contains a connection key. */
export class DeviceError extends Error {
  /** The device is unreachable or the link dropped (as opposed to a refused command). */
  readonly lost: boolean;
  constructor(message: string, lost = false) {
    super(message);
    this.lost = lost;
  }
}

/** One thing the funscript is played on. Positions are in VIDEO time; the driver applies the tuning. */
export interface DeviceDriver {
  readonly id: "handy" | "intiface";
  readonly label: string;
  /** Connects and loads the script. Rejects with a DeviceError. */
  prepare(script: Script, tuning: Tuning): Promise<void>;
  /** Checks the connection without loading a script (settings test). */
  probe?(): Promise<void>;
  /** The video plays from `videoMs` at `rate` starting now. */
  play(videoMs: number, rate: number): Promise<void>;
  /** The tuning changed while loaded (offset or invert). Resumes at `videoMs` when `playing`. */
  retune(tuning: Tuning, videoMs: number, rate: number, playing: boolean): Promise<void>;
  /** Stops movement but stays connected. Must be safe to call at any time, repeatedly. */
  stop(): Promise<void>;
  /**
   * A safety stop (app in the background, another device lost): stops and, where the protocol allows,
   * drops the link so the device cannot keep running if the stop message is lost. The driver
   * reconnects on the next `play`.
   */
  halt?(): Promise<void>;
  /** Stops and releases the connection. */
  dispose(): Promise<void>;
  /** Called when the link breaks on its own. */
  onLost?: (reason: string) => void;
}

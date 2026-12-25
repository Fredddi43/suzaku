// Import the deep-link module first so its native object exists before the first scene
// connects and can buffer the URL that launched the app.
import "./ui/linking.ts";
import { registerApp } from "nitro-ui-renderer";
import { App } from "./App";

registerApp(App);

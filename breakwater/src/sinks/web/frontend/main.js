// Entry point of the web UI. Every module sets itself up when it is imported, including subscribing
// to the server messages it needs, so we only connect once all of them are loaded.

import "./canvas.js";
import "./endpoints.js";
import "./stats.js";
import "./chat.js";
import "./network.js";
import { connect } from "./connection.js";

connect();

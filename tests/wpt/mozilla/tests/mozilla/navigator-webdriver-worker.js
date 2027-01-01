"use strict";

// The webdriver attribute belongs to Navigator only, so a worker global must not
// expose it through WorkerNavigator either. https://w3c.github.io/webdriver/#interface
const descriptor = Object.getOwnPropertyDescriptor(WorkerNavigator.prototype, "webdriver");

self.postMessage({
  inNavigator: "webdriver" in self.navigator,
  onPrototype: descriptor !== undefined,
});

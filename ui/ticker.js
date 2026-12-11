// Steady 30 ticks a second, even while the player's window is hidden
setInterval(() => postMessage(0), 1000 / 30)

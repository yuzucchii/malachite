//! Unix-socket server: `SzClientFrame` in, `SzServerFrame` out (mlc-protocol
//! wire framing). One task per connection; `Hello` first; `Subscribe` turns on
//! event push. Socket mode 0600; a stale socket is replaced, a live one refused.

-- The UI half of the message core: `rb.ui.msg`, the views that draw
-- (`rb.ui.msg.views`) and the claim that puts the host's notices into the
-- pipeline (`rb.ui.msg.claim`). `/messages` lives in runtime/ui.

rb.ui.msg = require("rb.ui.msg")
require("rb.ui.msg.views")
require("rb.ui.msg.claim").setup()

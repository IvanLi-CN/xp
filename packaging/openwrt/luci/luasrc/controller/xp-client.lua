-- LuCI controller for the xp-client management page.

module("luci.controller.xp-client", package.seeall)

function index()
	entry({"admin", "services", "xp-client"}, view("xp-client"), _("XP Client"), 60)
end

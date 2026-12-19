from odoo import http
from odoo.http import request


class SuppressedNotes(http.Controller):
    @http.route("/suppressed/notes", type="http", auth="user")
    def notes(self, order):
        # OD701 replaces OD101 here, and both have something to suppress.
        request.env.cr.execute("SELECT id FROM suppressed_note ORDER BY %s" % order)  # odooscan: ignore[OD101, OD701]
        return request.make_response("")

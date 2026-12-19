from odoo import fields, models


class SuppressedMemo(models.AbstractModel):
    _name = "suppressed.memo"
    _description = "Suppressed memo"

    # broken.py may define what OD201 looks for, but not what OD103 does.
    partner_id = fields.Many2one("res.partner")  # odooscan: ignore[OD103, OD201]

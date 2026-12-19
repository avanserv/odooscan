from odoo import fields, models


class SuppressedNote(models.Model):
    _name = "suppressed.note"
    _description = "Suppressed note"

    name = fields.Char()
    partner_id = fields.Many2one("res.partner")  # odooscan: ignore[OD201]
    total = fields.Monetary()  # odooscan: ignore[OD212] an addon adds the currency

    def note_trailing(self):
        self.env.cr.commit()  # odooscan: ignore[OD103]
        return self.name  # odooscan: ignore[OD103]

    def _note_partly(self, table):
        self.env.cr.execute("DELETE FROM %s" % table)  # odooscan: ignore[OD101,OD103, OD121]

    def note_unknown(self):
        self.env.cr.commit()  # odooscan: ignore[OD103, OD199, od103, cursor-commit, OD1]

    def note_standalone(self):
        # odooscan: ignore[OD103]
        self.env.cr.commit()
        # odooscan: ignore[OD103]
        return self.name

    def note_stacked(self):
        # odooscan: ignore[OD103]
        # odooscan: ignore[OD121]
        self.env.cr.rollback()

    def _note_both(self, table):
        # odooscan: ignore[OD101]
        return self.env.cr.execute("VACUUM %s" % table) or self.env.cr.commit()  # odooscan: ignore[OD103]

    def note_named(self):
        # odooscan: ignore[OD001]
        # odooscan: ignore[OD103]
        self.ensure_one()
        return self.name  # odooscan: ignore[OD103, OD001]

    def note_silent(self):
        self.ensure_one()  # odooscan: ignore
        return self.name  # noqa: OD103

    # odooscan: ignore[OD103]

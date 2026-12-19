from odoo import fields, models


class LegacyLedger(models.Model):
    _name = "legacy.ledger"
    _description = "Legacy ledger"

    name = fields.Char(group_operator="max")  # odooscan: ignore[OD108]


class LegacyLedgerQuiet(models.Model):
    _inherit = "legacy.ledger"
    _log_access = False

    def x_ledger_stamps(self):
        self.env.cr.execute("SELECT l.name, l.create_date, l.__last_update FROM legacy_ledger l")
        return self.env.cr.fetchall()


class LegacyJournal(models.Model):  # odooscan: ignore[OD401]
    _name = "legacy.journal"
    _description = "Legacy journal"

    name = fields.Char()
    memo = fields.Text(track_visibility="onchange")


class LedgerStamp:
    stamp = fields.Char()


class LegacyStamped(LedgerStamp, models.Model):  # odooscan: ignore[OD401]
    _name = "legacy.stamped"
    _description = "Legacy stamped"

    def x_stamped(self):
        return self.search([("stamp", "=", "a")])

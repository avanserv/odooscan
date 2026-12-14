from odoo import fields, models


class LegacyStampAsync(models.Model):
    _inherit = "legacy.stamp"

    async = fields.Boolean()

    def await(self):
        return self.async

    def _describe(self):
        return f"{dict(async=1, await=2)}"

    async def _describe_later(self):
        return f"{dict(async=1, await=2)}"

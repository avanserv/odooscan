from odoo import fields, models

KINDS = [".lens", ".glass"]

for kind in KINDS:

    class Lens(models.Model):
        _name = "project" + kind

        name = fields.Char()

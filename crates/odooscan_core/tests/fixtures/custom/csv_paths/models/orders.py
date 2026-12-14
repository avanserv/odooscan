from odoo import fields, models

PARENTS = {"cp.box": "box_id"}


class CpTag(models.Model):
    _name = "cp.tag"
    _description = "Tag"

    name = fields.Char()


class CpOrder(models.Model):
    _name = "cp.order"
    _description = "Order"

    name = fields.Char()
    note = fields.Char()
    partner_id = fields.Many2one("res.partner")
    tag_ids = fields.Many2many("cp.tag")
    line_ids = fields.One2many("cp.line", "order_id")
    crate_ids = fields.One2many("cp.crate", "order_id")
    line_attributes = fields.PropertiesDefinition("Line attributes")


class CpLine(models.Model):
    _name = "cp.line"
    _description = "Order line"

    name = fields.Char()
    order_id = fields.Many2one("cp.order")
    tag_id = fields.Many2one("cp.tag")
    part_ids = fields.One2many("cp.part", "line_id")
    attributes = fields.Properties("Attributes", definition="order_id.line_attributes")


class CpPart(models.Model):
    _name = "cp.part"
    _description = "Line part"

    name = fields.Char()
    line_id = fields.Many2one("cp.line")


class CpBox(models.Model):
    _name = "cp.box"
    _description = "Box"

    label = fields.Char()


class CpCrate(models.Model):
    _name = "cp.crate"
    _description = "A crate whose delegate only a run reads"
    _inherits = PARENTS

    box_id = fields.Many2one("cp.box", required=True, ondelete="cascade")
    order_id = fields.Many2one("cp.order")


class CpFee(models.Model):
    _name = "cp.fee"
    _description = "Fee"

    name = fields.Char(required=True)

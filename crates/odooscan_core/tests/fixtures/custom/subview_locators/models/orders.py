from odoo import fields, models


class SlOrder(models.Model):
    _name = "sl.order"
    _description = "Locator order"

    name = fields.Char()
    state = fields.Selection([("draft", "Draft"), ("done", "Done")])
    line_ids = fields.One2many("sl.line", "order_id")
    plain_ids = fields.One2many("sl.plain", "order_id")
    tag_ids = fields.Many2many("sl.tag")
    side_ids = fields.Many2many("sl.line")
    parent_id = fields.Many2one("sl.order")
    child_ids = fields.One2many("sl.order", "parent_id")
    # Only keeps the OD304 misread of a field placed beside a locator (task 3863) out of the
    # snapshot: located_sub_form_subs places sub_ids so, read on this model. Remove it with 3863.
    sub_ids = fields.Many2many("sl.sub")


class SlLine(models.Model):
    _name = "sl.line"
    _description = "Locator line"

    name = fields.Char()
    order_id = fields.Many2one("sl.order")
    sub_ids = fields.One2many("sl.sub", "line_id")
    tag_ids = fields.Many2many("sl.line.tag")


class SlSub(models.Model):
    _name = "sl.sub"
    _description = "Locator sub-line"

    name = fields.Char()
    line_id = fields.Many2one("sl.line")
    depth = fields.Integer()
    tag_ids = fields.Many2many("sl.sub.tag")


class SlPlain(models.Model):
    _name = "sl.plain"
    _description = "Locator plain line"

    order_id = fields.Many2one("sl.order")
    weight = fields.Float()


class SlTag(models.Model):
    _name = "sl.tag"
    _description = "Locator order tag"

    name = fields.Char()


class SlLineTag(models.Model):
    _name = "sl.line.tag"
    _description = "Locator line tag"

    name = fields.Char()
    hue = fields.Char()


class SlSubTag(models.Model):
    _name = "sl.sub.tag"
    _description = "Locator sub-line tag"

    name = fields.Char()
    shade = fields.Char()

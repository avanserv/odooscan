from odoo import api, fields, models


class DataTicket(models.Model):
    _inherit = "data.ticket"
    _rec_name = "x_text"
    _active_name = "x_active"

    dep_amount = fields.Monetary()
    dep_related = fields.Char(related="x_text")
    dep_wrong_type = fields.Integer(related="x_partner_id.name")
    dep_line_ids = fields.One2many("data.ticket.line", "x_ticket_id")
    dep_reference = fields.Many2oneReference(model_field="x_res_model")
    dep_label = fields.Char(compute="_compute_dep_label")
    dep_depth = fields.Integer(compute="_compute_dep_depth")
    dep_demo = fields.Char(related="x_demo_text")

    @api.depends("x_depended")
    def _compute_dep_label(self):
        for ticket in self:
            ticket.dep_label = ticket.name

    @api.depends("x_parent_id.dep_depth")
    def _compute_dep_depth(self):
        for ticket in self:
            ticket.dep_depth = ticket.x_parent_id.dep_depth + 1

    def init(self):
        self.env.cr.execute("UPDATE data_ticket t SET name = t.x_column")


class DataTicketSlip(models.Model):
    _inherit = "data.ticket.slip"

    # data_fields has loaded, so the note's record of x_owner_id beats the stage's field.
    dep_owner_ticket_id = fields.Many2one(related="x_owner_id.ticket_id")
    dep_owner_kind = fields.Selection(related="x_owner_id.kind")


class DataTicketCard(models.Model):
    _inherit = "data.ticket.card"

    # The stage comes later here, so its x_owner_id decides.
    dep_card_kind = fields.Selection(related="x_owner_id.kind")


class DataTicketBase(models.Model):
    _inherit = "data.ticket.base"

    x_child_ref = fields.Char()
    x_child_text = fields.Many2one("res.partner")
    x_deep_ref = fields.Char()


class DataTicketMid(models.Model):
    _inherit = "data.ticket.mid"

    # data_fields has loaded, so its records on this model beat the fields of the base.
    dep_child_id = fields.Many2one(related="x_child_ref")

    def _child_refs(self):
        return self.search([("x_child_ref.name", "=", "a")])

    def _child_texts(self):
        return self.search([("x_child_text.name", "=", "a")])


class DataTicketLeaf(models.Model):
    _inherit = "data.ticket.leaf"

    def _deep_refs(self):
        return self.search([("x_deep_ref.name", "=", "a")])

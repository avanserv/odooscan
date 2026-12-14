from odoo import api, fields, models


class Base(models.AbstractModel):
    _name = "base"

    def _get_default_calendar_view(self):
        return None


class ResCountry(models.Model):
    _name = "res.country"

    name = fields.Char()
    code = fields.Char()


class ResCurrency(models.Model):
    _name = "res.currency"

    name = fields.Char()


class ResCompany(models.Model):
    _name = "res.company"

    name = fields.Char()


class ResPartner(models.Model):
    _name = "res.partner"

    name: str = fields.Char()
    type = fields.Selection([("contact", "Contact"), ("invoice", "Invoice")], required=True, default="contact")
    country_id = fields.Many2one("res.country")
    parent_id = fields.Many2one("res.partner")
    child_ids = fields.One2many("res.partner", "parent_id")
    short_name = fields.Char(compute="_compute_short_name", store=True, readonly=False)

    def _compute_short_name(self):
        for partner in self:
            partner.short_name = (partner.name or "")[:12]


class ResUsers(models.Model):
    _name = "res.users"

    login = fields.Char()
    password = fields.Char(compute="_x_blank_secret", inverse="_x_keep_secret")

    def _x_blank_secret(self):
        self.update({"password": None})

    def _x_keep_secret(self):
        pass


class ResGroups(models.Model):
    _name = "res.groups"

    name = fields.Char()


class IrUiView(models.Model):
    _name = "ir.ui.view"

    name = fields.Char()
    model = fields.Char()
    type = fields.Char()
    key = fields.Char()
    arch = fields.Text()
    arch_base = fields.Text()
    inherit_id = fields.Many2one("ir.ui.view")
    mode = fields.Char()
    priority = fields.Integer()


class IrUiMenu(models.Model):
    _name = "ir.ui.menu"

    name = fields.Char()


class IrModuleModule(models.Model):
    _name = "ir.module.module"

    name = fields.Char()


class IrActionsActWindow(models.Model):
    _name = "ir.actions.act_window"

    name = fields.Char()
    view_mode = fields.Char()
    res_model = fields.Char()
    domain = fields.Char()
    context = fields.Char()
    view_id = fields.Many2one("ir.ui.view")
    view_ids = fields.One2many("ir.actions.act_window.view", "act_window_id")


class IrActionsActWindowView(models.Model):
    _name = "ir.actions.act_window.view"

    view_mode = fields.Char()
    view_id = fields.Many2one("ir.ui.view")
    act_window_id = fields.Many2one("ir.actions.act_window")


class IrModelAccess(models.Model):
    _name = "ir.model.access"

    name = fields.Char()
    active = fields.Boolean()
    model_id = fields.Many2one("ir.model")
    group_id = fields.Many2one("res.groups")
    perm_read = fields.Boolean()
    perm_write = fields.Boolean()
    perm_create = fields.Boolean()
    perm_unlink = fields.Boolean()


class IrRule(models.Model):
    _name = "ir.rule"

    name = fields.Char()
    active = fields.Boolean()
    model_id = fields.Many2one("ir.model")
    groups = fields.Many2many("res.groups")
    domain_force = fields.Text()
    perm_read = fields.Boolean()
    perm_write = fields.Boolean()
    perm_create = fields.Boolean()
    perm_unlink = fields.Boolean()


class IrAccess(models.Model):
    _name = "ir.access"

    name = fields.Char()
    active = fields.Boolean()
    model_id = fields.Many2one("ir.model")
    group_id = fields.Many2one("res.groups")
    operation = fields.Char()
    domain = fields.Char()


class IrProperty(models.Model):
    _name = "ir.property"

    name = fields.Char()
    value_text = fields.Text()


class IrModel(models.Model):
    _name = "ir.model"

    name = fields.Char()
    model = fields.Char()
    field_id = fields.One2many("ir.model.fields", "model_id")
    rule_ids = fields.One2many("ir.rule", "model_id")


class IrModelFields(models.Model):
    _name = "ir.model.fields"

    name = fields.Char()
    model = fields.Char()
    model_id = fields.Many2one("ir.model")
    ttype = fields.Char()
    relation = fields.Char()
    relation_field = fields.Char()
    state = fields.Char()
    help = fields.Text(translate=True)


class IrActionsServer(models.Model):
    _name = "ir.actions.server"

    name = fields.Char()
    state = fields.Selection([("object_write", "Set fields"), ("code", "Python"), ("multi", "Chain")])
    code = fields.Text()
    model_id = fields.Many2one("ir.model")
    parent_id = fields.Many2one("ir.actions.server")
    child_ids = fields.One2many("ir.actions.server", "parent_id")


class IrActionsReport(models.Model):
    _name = "ir.actions.report"

    name = fields.Char()
    model = fields.Char()
    report_type = fields.Selection([("qweb-html", "Page"), ("qweb-pdf", "Document"), ("qweb-text", "Plain")])
    report_name = fields.Char()
    report_file = fields.Char()
    print_report_name = fields.Char()


class IrActionsReportXml(models.Model):
    _name = "ir.actions.report.xml"

    name = fields.Char()
    model = fields.Char()
    report_name = fields.Char()
    attachment_use = fields.Boolean()


class IrCron(models.Model):
    _name = "ir.cron"
    _inherits = {"ir.actions.server": "ir_actions_server_id"}

    ir_actions_server_id = fields.Many2one("ir.actions.server", required=True, ondelete="restrict")
    active = fields.Boolean()


class IrHttp(models.AbstractModel):
    _name = "ir.http"

    @classmethod
    def _handle_error(cls, exception):
        return exception


class IrAttachment(models.Model):
    _name = "ir.attachment"

    name = fields.Char()
    res_model = fields.Char()
    res_id = fields.Integer()
    public = fields.Boolean()
    raw = fields.Binary()
    datas = fields.Binary()
    db_datas = fields.Binary()


class IrActionsClient(models.Model):
    _name = "ir.actions.client"

    name = fields.Char()
    tag = fields.Char()


class IrSequence(models.Model):
    _name = "ir.sequence"

    def next_by_code(self, sequence_code):
        return sequence_code


class IrModelCustom(models.Model):
    _inherit = "ir.model"

    dependent_project_id = fields.Many2one("project.project")
    custom_card_id = fields.Many2one("x_custom_card")

    def _custom_class(self, data):
        class CustomModel(models.Model):
            _name = data["model"]

        return CustomModel


class IrAsset(models.Model):
    _name = "ir.asset"

    name = fields.Char(required=True)
    bundle = fields.Char(required=True)
    directive = fields.Char()
    path = fields.Char(required=True)
    active = fields.Boolean()


class IrDefault(models.Model):
    _name = "ir.default"

    field_id = fields.Many2one("ir.model.fields", required=True)
    user_id = fields.Many2one("res.users")
    company_id = fields.Many2one("res.company")
    condition = fields.Char()
    json_value = fields.Char(required=True)

    @api.model_create_multi
    def create(self, vals_list):
        return super().create(vals_list)

    @api.model
    def set(self, model, field, value, **owner):
        return True

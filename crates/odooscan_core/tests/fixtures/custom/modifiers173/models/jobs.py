from odoo import fields, models


class ModifierTask(models.Model):
    _name = "modifier.task"
    _description = "Modifier task"

    name = fields.Char()
    state = fields.Char()
    note = fields.Char()
    user_id = fields.Many2one("res.users")
    start = fields.Date()
    stint_ids = fields.One2many("modifier.stint", "task_id")
    crew_id = fields.Many2one("modifier.crew")


class ModifierStint(models.Model):
    _name = "modifier.stint"
    _description = "Modifier stint"

    task_id = fields.Many2one("modifier.task")
    peer_ids = fields.Many2many("modifier.task")


class ModifierCrew(models.Model):
    _name = "modifier.crew"
    _description = "Modifier crew"

    name = fields.Char()
    rank = fields.Integer()

    def action_rank(self):
        return True
